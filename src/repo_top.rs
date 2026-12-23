use std::collections::HashSet;
use std::ffi::OsString;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rayon::prelude::*;

use crate::git_vcs::{
    bytes_to_path_buf, finish_stderr, git_command, normalize_canonical_path,
    run_cancellable_output, sanitize_git_env, spawn_stderr_collector, LfsCancelToken,
    SUBPROCESS_STDERR_CAP, SUBPROCESS_STDERR_DRAIN_WAIT,
};

const SCAN_BATCH_SIZE: usize = 16;
const SCAN_FLUSH_INTERVAL: Duration = Duration::from_millis(50);
const MAX_PREVIEW_BYTES: usize = 64 * 1024;
const MAX_STATUS_PREVIEW_LINES: usize = 60;
const MAX_LOCAL_COMMITS_PREVIEW: usize = 20;
const MAX_RECENT_COMMITS_PREVIEW: usize = 15;
const LOG_PREVIEW_FORMAT: &str =
    "--format=format:%C(yellow)%h%C(reset) %C(auto)%d%C(reset) %s %C(dim)(%cr, %ae)%C(reset)";

/// Per-project status collected during an Android `repo` workspace scan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepoProjectStatus {
    pub rel_path: PathBuf,
    pub abs_path: PathBuf,
    pub branch: Option<String>,
    pub dirty_files: usize,
    /// `true` when `HEAD` exists and its commit SHA does not match any `refs/remotes/*` ref.
    pub head_not_remote: bool,
    /// Number of commits reachable from `HEAD` that are not reachable from any `refs/remotes/*` ref.
    pub local_commits: usize,
    pub error: Option<String>,
    pub scanned: bool,
}

impl RepoProjectStatus {
    pub fn placeholder(repo_top: &Path, rel_path: PathBuf) -> Self {
        let abs_path = repo_top.join(&rel_path);
        Self {
            rel_path,
            abs_path,
            branch: None,
            dirty_files: 0,
            head_not_remote: false,
            local_commits: 0,
            error: None,
            scanned: false,
        }
    }

    /// Returns `true` when this project has dirty working-tree/index files or
    /// its `HEAD` does not match any remote ref.
    pub fn is_changed(&self) -> bool {
        self.dirty_files > 0 || self.head_not_remote
    }
}

pub enum RepoScanEvent {
    /// Emitted as soon as `repo list -p` finishes with all project paths sorted alphabetically.
    ProjectsListed { paths: Vec<PathBuf> },
    /// Incremental batch of inspected project statuses keyed by index into `ProjectsListed::paths`.
    Batch {
        updates: Vec<(usize, RepoProjectStatus)>,
    },
    /// All projects have been inspected.
    Finished { elapsed_ms: f32 },
    /// Fatal error preventing workspace listing (e.g., `repo` missing or non-zero exit).
    Error(String),
}

pub struct RepoScanHandle {
    pub rx: Receiver<RepoScanEvent>,
    cancel: Arc<LfsCancelToken>,
}

impl RepoScanHandle {
    #[cfg(test)]
    pub(crate) fn from_rx(rx: Receiver<RepoScanEvent>) -> Self {
        Self {
            rx,
            cancel: Arc::new(LfsCancelToken::new()),
        }
    }

    pub fn cancel(&self) {
        self.cancel.cancel();
    }
}

impl Drop for RepoScanHandle {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

pub struct RepoPreviewResult {
    pub generation: u64,
    pub text: String,
}

/// Validates `dir` and walks up its ancestors to find the enclosing Android `repo`
/// workspace root (the directory containing `.repo/`).
pub fn find_android_repo_top(dir: &Path) -> Result<PathBuf, String> {
    if dir.as_os_str().is_empty() {
        return Err("Repo top path must not be empty.".into());
    }
    if !dir.exists() {
        return Err(format!("Path does not exist: {}", dir.display()));
    }
    if !dir.is_dir() {
        return Err(format!(
            "--repo-top requires a directory path: {}",
            dir.display()
        ));
    }
    let canon = normalize_canonical_path(dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf()));
    for ancestor in canon.ancestors() {
        if ancestor.join(".repo").is_dir() {
            return Ok(ancestor.to_path_buf());
        }
    }
    Err(format!(
        "Not an Android repo workspace (no .repo directory found at or above {}).",
        dir.display()
    ))
}

/// Parses newline-separated project paths from `repo list -p` raw bytes,
/// preserving non-UTF-8 Unix paths, sorting alphabetically, and deduplicating.
pub fn parse_repo_list_bytes(stdout: &[u8]) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = stdout
        .split(|&b| b == b'\n')
        .map(|line| {
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            let start = line
                .iter()
                .position(|b| !b.is_ascii_whitespace())
                .unwrap_or(line.len());
            let end = line
                .iter()
                .rposition(|b| !b.is_ascii_whitespace())
                .map_or(start, |i| i + 1);
            &line[start..end]
        })
        .filter(|line| !line.is_empty())
        .map(bytes_to_path_buf)
        .collect();
    paths.sort();
    paths.dedup();
    paths
}

/// Parses the `## ...` header record from `git status --porcelain=v1 -z --branch`.
fn parse_porcelain_branch(header: &str) -> Option<String> {
    let rest = header.strip_prefix("## ")?.trim();
    if rest.is_empty() || rest == "HEAD (no branch)" {
        return None;
    }
    let branch_part = rest
        .strip_prefix("No commits yet on ")
        .or_else(|| rest.strip_prefix("Initial commit on "))
        .unwrap_or(rest);
    let name = branch_part
        .split("...")
        .next()
        .unwrap_or(branch_part)
        .trim();
    if name.is_empty() || name == "HEAD" {
        None
    } else {
        Some(name.to_owned())
    }
}

/// Parses `git status --porcelain=v1 -z --branch --untracked-files=normal` output
/// into `(current_branch, dirty_entry_count)`.
pub fn parse_porcelain_z_status(stdout: &[u8]) -> (Option<String>, usize) {
    let mut branch = None;
    let mut dirty_files = 0usize;
    let mut parts = stdout.split(|&b| b == 0);
    while let Some(rec) = parts.next() {
        if rec.is_empty() {
            continue;
        }
        if rec.starts_with(b"## ") {
            if branch.is_none() {
                branch = parse_porcelain_branch(&String::from_utf8_lossy(rec));
            }
            continue;
        }
        if rec.len() < 4 || rec[2] != b' ' {
            continue;
        }
        dirty_files += 1;
        // Rename/copy porcelain -z entries emit a second NUL-terminated source path.
        if matches!(rec[0], b'R' | b'C') || matches!(rec[1], b'R' | b'C') {
            let _ = parts.next();
        }
    }
    (branch, dirty_files)
}

/// Parses `git show-ref --head --dereference` output and reports
/// `(head_sha, head_not_remote)`.
pub fn parse_show_ref_head_remote(stdout: &str) -> (Option<String>, bool) {
    let mut head_sha: Option<String> = None;
    let mut remote_shas: HashSet<&str> = HashSet::new();
    for line in stdout.lines() {
        let Some((sha, refname)) = line.split_once(' ') else {
            continue;
        };
        if refname == "HEAD" {
            head_sha = Some(sha.to_owned());
        } else if refname.starts_with("refs/remotes/") {
            remote_shas.insert(sha);
        }
    }
    let head_not_remote = head_sha
        .as_deref()
        .is_some_and(|sha| !remote_shas.contains(sha));
    (head_sha, head_not_remote)
}

/// Inspects one Git project inside `repo_top`, returning `None` if cancelled.
pub fn inspect_repo_project(
    repo_top: &Path,
    rel_path: &Path,
    cancel: &LfsCancelToken,
) -> Option<RepoProjectStatus> {
    if cancel.is_cancelled() {
        return None;
    }
    let abs_path = repo_top.join(rel_path);
    if !abs_path.is_dir() {
        return Some(RepoProjectStatus {
            rel_path: rel_path.to_path_buf(),
            abs_path,
            branch: None,
            dirty_files: 0,
            head_not_remote: false,
            local_commits: 0,
            error: Some("Directory missing".into()),
            scanned: true,
        });
    }

    let mut error: Option<String> = None;

    // 1. Check whether HEAD matches any `refs/remotes/*` ref (fast ~2ms check).
    let mut show_ref_cmd = git_command(&abs_path);
    show_ref_cmd.args(["show-ref", "--head", "--dereference"]);
    let head_not_remote = match run_cancellable_output(&mut show_ref_cmd, cancel) {
        Ok(Some(out)) => {
            if out.status.success() {
                let stdout = String::from_utf8_lossy(&out.stdout);
                parse_show_ref_head_remote(&stdout).1
            } else if out.status.code() == Some(1)
                && out.stdout.is_empty()
                && out.stderr.is_empty()
            {
                // Newly initialized repository with no refs / unborn HEAD.
                false
            } else {
                let err = String::from_utf8_lossy(&out.stderr).trim().to_owned();
                error = Some(if err.is_empty() {
                    format!("git show-ref exited with {}", out.status)
                } else {
                    err
                });
                false
            }
        }
        Ok(None) => return None,
        Err(err) => {
            error = Some(format!("git show-ref failed: {err}"));
            false
        }
    };

    // 2. Check working tree / index dirtiness and current branch in a single command.
    // `--no-ahead-behind` skips expensive upstream rev-walks when tracking branches
    // lag far behind their remote.
    let mut status_cmd = git_command(&abs_path);
    status_cmd.args([
        "status",
        "--porcelain=v1",
        "-z",
        "--branch",
        "--no-ahead-behind",
        "--untracked-files=normal",
        "--ignore-submodules",
    ]);
    let (branch, dirty_files) = match run_cancellable_output(&mut status_cmd, cancel) {
        Ok(Some(out)) => {
            if out.status.success() {
                parse_porcelain_z_status(&out.stdout)
            } else {
                if error.is_none() {
                    let err = String::from_utf8_lossy(&out.stderr).trim().to_owned();
                    error = Some(if err.is_empty() {
                        format!("git status exited with {}", out.status)
                    } else {
                        err
                    });
                }
                (None, 0)
            }
        }
        Ok(None) => return None,
        Err(err) => {
            if error.is_none() {
                error = Some(format!("git status failed: {err}"));
            }
            (None, 0)
        }
    };

    // 3. Only when HEAD is not at any remote ref, count commits ahead of all remotes.
    let local_commits = if head_not_remote && error.is_none() {
        let mut rev_list_cmd = git_command(&abs_path);
        rev_list_cmd.args(["rev-list", "--count", "HEAD", "--not", "--remotes", "--"]);
        match run_cancellable_output(&mut rev_list_cmd, cancel) {
            Ok(Some(out)) if out.status.success() => String::from_utf8_lossy(&out.stdout)
                .trim()
                .parse::<usize>()
                .unwrap_or(0),
            Ok(None) => return None,
            _ => 0,
        }
    } else {
        0
    };

    Some(RepoProjectStatus {
        rel_path: rel_path.to_path_buf(),
        abs_path,
        branch,
        dirty_files,
        head_not_remote,
        local_commits,
        error,
        scanned: true,
    })
}

/// Spawns a cancellable background scan using `repo list -p` followed by a
/// multi-threaded Rayon inspection of every project's Git status and HEAD ref.
pub fn spawn_repo_scan(notifier: crate::RepaintNotifier, repo_top: PathBuf) -> RepoScanHandle {
    spawn_repo_scan_with_bin(notifier, repo_top, OsString::from("repo"))
}

pub(crate) fn spawn_repo_scan_with_bin(
    notifier: crate::RepaintNotifier,
    repo_top: PathBuf,
    repo_bin: OsString,
) -> RepoScanHandle {
    let (tx, rx) = mpsc::channel();
    let cancel = Arc::new(LfsCancelToken::new());
    let cancel_worker = Arc::clone(&cancel);

    let spawn_res = thread::Builder::new()
        .name("contra-repo-scan".into())
        .spawn(move || {
            run_repo_scan_worker(notifier, repo_top, repo_bin, tx, cancel_worker);
        });
    if let Err(err) = spawn_res {
        // Fallback: if thread creation itself fails, surface the error cleanly.
        let (err_tx, err_rx) = mpsc::channel();
        let _ = err_tx.send(RepoScanEvent::Error(format!(
            "Failed to start repo scan thread: {err}"
        )));
        return RepoScanHandle { rx: err_rx, cancel };
    }
    RepoScanHandle { rx, cancel }
}

fn run_repo_scan_worker(
    notifier: crate::RepaintNotifier,
    repo_top: PathBuf,
    repo_bin: OsString,
    tx: mpsc::Sender<RepoScanEvent>,
    cancel: Arc<LfsCancelToken>,
) {
    let start = Instant::now();
    let mut list_cmd = Command::new(&repo_bin);
    sanitize_git_env(&mut list_cmd);
    list_cmd.current_dir(&repo_top).args(["list", "-p"]);

    let list_out = match run_cancellable_output(&mut list_cmd, &cancel) {
        Ok(Some(out)) => out,
        Ok(None) => return,
        Err(err) => {
            let _ = tx.send(RepoScanEvent::Error(format!(
                "Failed to run `{} list -p`: {err}",
                repo_bin.to_string_lossy()
            )));
            notifier.request_repaint();
            return;
        }
    };
    if !list_out.status.success() {
        let stderr = String::from_utf8_lossy(&list_out.stderr).trim().to_owned();
        let detail = if stderr.is_empty() {
            format!("exit status {}", list_out.status)
        } else {
            stderr
        };
        let _ = tx.send(RepoScanEvent::Error(format!(
            "`{} list -p` failed: {detail}",
            repo_bin.to_string_lossy()
        )));
        notifier.request_repaint();
        return;
    }

    let paths = parse_repo_list_bytes(&list_out.stdout);
    if cancel.is_cancelled() {
        return;
    }
    if tx
        .send(RepoScanEvent::ProjectsListed {
            paths: paths.clone(),
        })
        .is_err()
    {
        return;
    }
    notifier.request_repaint();

    if paths.is_empty() {
        let _ = tx.send(RepoScanEvent::Finished {
            elapsed_ms: start.elapsed().as_secs_f32() * 1000.0,
        });
        notifier.request_repaint();
        return;
    }

    // Use a dedicated bounded pool so parallel `git` checks do not starve global
    // Rayon tasks or over-subscribe `git`'s internal index-preload threads.
    let worker_threads = thread::available_parallelism()
        .map_or(8, |n| n.get().clamp(4, 24))
        .min(paths.len().max(1));
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(worker_threads)
        .thread_name(|idx| format!("contra-repo-git-{idx}"))
        .build();

    let batch_state = Mutex::new((Vec::<(usize, RepoProjectStatus)>::new(), Instant::now()));
    let scan_one = |idx: usize| {
        let Some(status) = inspect_repo_project(&repo_top, &paths[idx], &cancel) else {
            return;
        };
        let flushed = {
            let mut guard = batch_state.lock().unwrap_or_else(|e| e.into_inner());
            guard.0.push((idx, status));
            if guard.0.len() >= SCAN_BATCH_SIZE || guard.1.elapsed() >= SCAN_FLUSH_INTERVAL {
                guard.1 = Instant::now();
                Some(std::mem::take(&mut guard.0))
            } else {
                None
            }
        };
        if let Some(updates) = flushed {
            if tx.send(RepoScanEvent::Batch { updates }).is_ok() {
                notifier.request_repaint();
            }
        }
    };

    match pool {
        Ok(pool) => pool.install(|| {
            (0..paths.len()).into_par_iter().for_each(scan_one);
        }),
        Err(_) => {
            (0..paths.len()).into_par_iter().for_each(scan_one);
        }
    }

    if cancel.is_cancelled() {
        return;
    }
    let remaining = {
        let mut guard = batch_state.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut guard.0)
    };
    if !remaining.is_empty() {
        let _ = tx.send(RepoScanEvent::Batch { updates: remaining });
    }
    let _ = tx.send(RepoScanEvent::Finished {
        elapsed_ms: start.elapsed().as_secs_f32() * 1000.0,
    });
    notifier.request_repaint();
}

/// Runs `cmd` while draining stderr concurrently (preventing pipe-buffer
/// deadlocks) and capturing up to `max_bytes` of stdout, terminating early if
/// stdout exceeds the cap so large dirty trees cannot stall preview rendering.
fn run_command_bounded_stdout(
    cmd: &mut Command,
    max_bytes: usize,
) -> Result<(String, bool), String> {
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|err| format!("Failed to spawn process: {err}"))?;
    let stderr_collector = child
        .stderr
        .take()
        .and_then(|stderr| spawn_stderr_collector(stderr, SUBPROCESS_STDERR_CAP));
    let mut buf = Vec::new();
    let mut truncated = false;
    if let Some(mut stdout) = child.stdout.take() {
        let mut chunk = [0u8; 8192];
        loop {
            match stdout.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    let room = max_bytes.saturating_sub(buf.len());
                    if n <= room {
                        buf.extend_from_slice(&chunk[..n]);
                    } else {
                        buf.extend_from_slice(&chunk[..room]);
                        truncated = true;
                        let _ = child.kill();
                        break;
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => {
                    drop(stdout);
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = finish_stderr(
                        stderr_collector,
                        SUBPROCESS_STDERR_CAP,
                        SUBPROCESS_STDERR_DRAIN_WAIT,
                    );
                    return Err(format!("Failed reading command output: {err}"));
                }
            }
        }
    }
    let status = child
        .wait()
        .map_err(|err| format!("Failed waiting for command: {err}"))?;
    let err_buf = finish_stderr(
        stderr_collector,
        SUBPROCESS_STDERR_CAP,
        SUBPROCESS_STDERR_DRAIN_WAIT,
    );
    if !truncated && !status.success() {
        let err = String::from_utf8_lossy(&err_buf).trim().to_owned();
        return Err(if err.is_empty() {
            format!("git exited with {status}")
        } else {
            err
        });
    }
    Ok((String::from_utf8_lossy(&buf).into_owned(), truncated))
}

fn run_git_bounded_stdout(
    repo_root: &Path,
    args: &[&str],
    max_bytes: usize,
) -> Result<(String, bool), String> {
    let mut cmd = git_command(repo_root);
    cmd.args(args);
    run_command_bounded_stdout(&mut cmd, max_bytes)
}

fn append_status_preview_lines(out: &mut String, text: &str, truncated: bool) {
    let mut emitted_truncation = false;
    for (shown, line) in text.lines().enumerate() {
        if shown >= MAX_STATUS_PREVIEW_LINES {
            out.push_str("\x1b[90m... (status truncated)\x1b[0m\n");
            emitted_truncation = true;
            break;
        }
        out.push_str(line);
        out.push('\n');
    }
    if truncated && !emitted_truncation {
        out.push_str("\x1b[90m... (status truncated)\x1b[0m\n");
    }
}

fn build_repo_project_preview(
    project_path: &Path,
    head_not_remote: bool,
    local_commits: usize,
) -> String {
    if !project_path.is_dir() {
        return format!("Directory does not exist: {}", project_path.display());
    }

    let mut out = String::new();
    let status_res = run_git_bounded_stdout(
        project_path,
        &[
            "-c",
            "color.status=always",
            "status",
            "--short",
            "--branch",
            "--untracked-files=normal",
            "--ignore-submodules",
        ],
        MAX_PREVIEW_BYTES / 2,
    );
    match status_res {
        Ok((text, truncated)) => append_status_preview_lines(&mut out, &text, truncated),
        Err(err) => {
            out.push_str(&format!("\x1b[31mgit status error: {err}\x1b[0m\n"));
        }
    }

    if local_commits > 0 {
        let local_limit = MAX_LOCAL_COMMITS_PREVIEW.to_string();
        if let Ok((text, truncated)) = run_git_bounded_stdout(
            project_path,
            &[
                "log",
                "--color=always",
                "--no-show-signature",
                LOG_PREVIEW_FORMAT,
                "-n",
                &local_limit,
                "HEAD",
                "--not",
                "--remotes",
                "--",
            ],
            MAX_PREVIEW_BYTES / 3,
        ) {
            let trimmed = text.trim_end();
            if !trimmed.is_empty() {
                out.push_str(&format!(
                    "\n\x1b[36mLocal commits ({local_commits}):\x1b[0m\n{trimmed}\n"
                ));
                if truncated || local_commits > MAX_LOCAL_COMMITS_PREVIEW {
                    out.push_str("\x1b[90m... (more local commits)\x1b[0m\n");
                }
            }
        }
    } else if head_not_remote {
        out.push_str(
            "\n\x1b[33mHEAD does not match any remote ref (0 commits ahead of remotes).\x1b[0m\n",
        );
    }

    let recent_limit = MAX_RECENT_COMMITS_PREVIEW.to_string();
    if let Ok((text, truncated)) = run_git_bounded_stdout(
        project_path,
        &[
            "log",
            "--color=always",
            "--no-show-signature",
            LOG_PREVIEW_FORMAT,
            "-n",
            &recent_limit,
            "HEAD",
            "--",
        ],
        MAX_PREVIEW_BYTES / 3,
    ) {
        let trimmed = text.trim_end();
        if !trimmed.is_empty() {
            out.push_str(&format!("\n\x1b[36mRecent commits:\x1b[0m\n{trimmed}\n"));
            if truncated {
                out.push_str("\x1b[90m... (truncated)\x1b[0m\n");
            }
        }
    }

    if out.is_empty() {
        "No preview available.".into()
    } else {
        out
    }
}

/// Spawns a background worker to load an ANSI-colored status + commit summary
/// for the currently selected Android repo project.
pub fn spawn_repo_project_preview(
    notifier: crate::RepaintNotifier,
    generation: u64,
    project_path: PathBuf,
    head_not_remote: bool,
    local_commits: usize,
) -> Receiver<RepoPreviewResult> {
    let (tx, rx) = mpsc::channel();
    let _ = thread::Builder::new()
        .name("contra-repo-preview".into())
        .spawn(move || {
            let text = build_repo_project_preview(&project_path, head_not_remote, local_commits);
            let _ = tx.send(RepoPreviewResult { generation, text });
            notifier.request_repaint();
        });
    rx
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn run_git(dir: &Path, args: &[&str]) -> String {
        let out = git_command(dir).args(args).output().unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn init_repo_with_remote(root: &Path) {
        let bare = root.join("_remote.git");
        fs::create_dir_all(&bare).unwrap();
        run_git(&bare, &["init", "--bare", "-q", "-b", "main"]);

        let work = root.join("proj");
        fs::create_dir_all(&work).unwrap();
        run_git(&work, &["init", "-q", "-b", "main"]);
        run_git(&work, &["config", "user.email", "dev@example.com"]);
        run_git(&work, &["config", "user.name", "Dev"]);
        fs::write(work.join("a.txt"), "v1\n").unwrap();
        run_git(&work, &["add", "a.txt"]);
        run_git(&work, &["commit", "-q", "-m", "initial"]);
        run_git(&work, &["remote", "add", "origin", bare.to_str().unwrap()]);
        run_git(&work, &["push", "-q", "-u", "origin", "main"]);
    }

    #[test]
    fn find_android_repo_top_resolves_root_and_subdir_and_rejects_non_repo() {
        let tmp = tempfile::tempdir().unwrap();
        let non_repo = tmp.path().join("plain");
        fs::create_dir_all(&non_repo).unwrap();
        assert!(find_android_repo_top(&non_repo).is_err());

        let top = tmp.path().join("android");
        let sub = top.join("frameworks/base");
        fs::create_dir_all(top.join(".repo")).unwrap();
        fs::create_dir_all(&sub).unwrap();
        let expected = top.canonicalize().unwrap();
        assert_eq!(find_android_repo_top(&top).unwrap(), expected);
        assert_eq!(find_android_repo_top(&sub).unwrap(), expected);
    }

    #[test]
    fn parsers_handle_repo_list_porcelain_and_show_ref() {
        let paths = parse_repo_list_bytes(b"cts\n\nart\nframeworks/base\r\nart\n");
        assert_eq!(
            paths,
            vec![
                PathBuf::from("art"),
                PathBuf::from("cts"),
                PathBuf::from("frameworks/base"),
            ]
        );

        let status = b"## topic...origin/main [ahead 2]\0 M src/a.rs\0R  new.rs\0old.rs\0?? extra.txt\0";
        assert_eq!(parse_porcelain_z_status(status), (Some("topic".into()), 3));

        let detached = b"## HEAD (no branch)\0";
        assert_eq!(parse_porcelain_z_status(detached), (None, 0));

        let unborn = b"## No commits yet on main\0";
        assert_eq!(parse_porcelain_z_status(unborn), (Some("main".into()), 0));

        let synced_refs =
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa HEAD\n\
             aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa refs/remotes/m/main\n";
        assert_eq!(
            parse_show_ref_head_remote(synced_refs),
            (Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into()), false)
        );

        let local_refs =
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb HEAD\n\
             aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa refs/remotes/m/main\n";
        assert_eq!(
            parse_show_ref_head_remote(local_refs),
            (Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into()), true)
        );
    }

    #[test]
    fn inspect_repo_project_detects_clean_dirty_local_commit_and_older_head() {
        let tmp = tempfile::tempdir().unwrap();
        init_repo_with_remote(tmp.path());
        let proj = tmp.path().join("proj");
        let cancel = LfsCancelToken::new();

        // 1. Clean & synced at remote ref -> not changed.
        let clean = inspect_repo_project(tmp.path(), Path::new("proj"), &cancel).unwrap();
        assert!(!clean.is_changed());
        assert_eq!(clean.dirty_files, 0);
        assert!(!clean.head_not_remote);
        assert_eq!(clean.local_commits, 0);
        assert_eq!(clean.branch.as_deref(), Some("main"));

        // 2. Dirty untracked/modified file -> changed.
        fs::write(proj.join("a.txt"), "v2\n").unwrap();
        fs::write(proj.join("new.txt"), "untracked\n").unwrap();
        let dirty = inspect_repo_project(tmp.path(), Path::new("proj"), &cancel).unwrap();
        assert!(dirty.is_changed());
        assert_eq!(dirty.dirty_files, 2);
        assert!(!dirty.head_not_remote);

        // 3. Committed local change -> head_not_remote == true, local_commits == 1.
        run_git(&proj, &["add", "a.txt", "new.txt"]);
        run_git(&proj, &["commit", "-q", "-m", "local commit"]);
        let local = inspect_repo_project(tmp.path(), Path::new("proj"), &cancel).unwrap();
        assert!(local.is_changed());
        assert_eq!(local.dirty_files, 0);
        assert!(local.head_not_remote);
        assert_eq!(local.local_commits, 1);

        // 4. Push commit, then detach at HEAD~1 -> HEAD is not at a remote ref (local_commits == 0).
        run_git(&proj, &["push", "-q", "origin", "main"]);
        let synced_again = inspect_repo_project(tmp.path(), Path::new("proj"), &cancel).unwrap();
        assert!(!synced_again.is_changed());

        run_git(&proj, &["checkout", "-q", "--detach", "HEAD~1"]);
        let behind = inspect_repo_project(tmp.path(), Path::new("proj"), &cancel).unwrap();
        assert!(behind.is_changed());
        assert!(behind.head_not_remote);
        assert_eq!(behind.local_commits, 0);
        assert_eq!(behind.branch, None);

        // 5. Missing directory reports error cleanly without panicking.
        let missing = inspect_repo_project(tmp.path(), Path::new("does_not_exist"), &cancel).unwrap();
        assert!(missing.error.is_some());
        assert!(missing.scanned);
    }

    #[cfg(unix)]
    #[test]
    fn spawn_repo_scan_streams_sorted_projects_and_statuses() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let top = tmp.path().join("workspace");
        fs::create_dir_all(top.join(".repo")).unwrap();

        // Create two git projects: `z_clean` (synced) and `a_dirty` (dirty + local commit).
        for name in ["z_clean", "a_dirty"] {
            let holder = tmp.path().join(format!("holder_{name}"));
            fs::create_dir_all(&holder).unwrap();
            init_repo_with_remote(&holder);
            let target = top.join(name);
            fs::rename(holder.join("proj"), &target).unwrap();
        }
        fs::write(top.join("a_dirty/extra.txt"), "dirty\n").unwrap();

        // Write a tiny fake `repo` executable that outputs projects in unsorted order.
        let fake_repo = tmp.path().join("fake-repo");
        fs::write(&fake_repo, "#!/bin/sh\necho z_clean\necho a_dirty\n").unwrap();
        let mut perms = fs::metadata(&fake_repo).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&fake_repo, perms).unwrap();

        let handle = spawn_repo_scan_with_bin(
            crate::RepaintNotifier::new(),
            top.clone(),
            fake_repo.into_os_string(),
        );
        let mut listed = Vec::new();
        let mut statuses: Vec<Option<RepoProjectStatus>> = Vec::new();
        let mut finished = false;
        while let Ok(ev) = handle.rx.recv_timeout(Duration::from_secs(10)) {
            match ev {
                RepoScanEvent::ProjectsListed { paths } => {
                    statuses = vec![None; paths.len()];
                    listed = paths;
                }
                RepoScanEvent::Batch { updates } => {
                    for (idx, st) in updates {
                        statuses[idx] = Some(st);
                    }
                }
                RepoScanEvent::Finished { .. } => {
                    finished = true;
                    break;
                }
                RepoScanEvent::Error(err) => panic!("unexpected scan error: {err}"),
            }
        }
        assert!(finished);
        assert_eq!(listed, vec![PathBuf::from("a_dirty"), PathBuf::from("z_clean")]);
        let a = statuses[0].as_ref().unwrap();
        let z = statuses[1].as_ref().unwrap();
        assert!(a.is_changed());
        assert_eq!(a.dirty_files, 1);
        assert!(!z.is_changed());
    }

    #[test]
    fn find_android_repo_top_handles_empty_file_and_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(find_android_repo_top(Path::new("")).is_err());

        let ws = tmp.path().join("android");
        let sub = ws.join("cts");
        fs::create_dir_all(ws.join(".repo")).unwrap();
        fs::create_dir_all(&sub).unwrap();
        let file = sub.join("README.txt");
        fs::write(&file, "hi\n").unwrap();
        assert!(find_android_repo_top(&file).is_err());

        #[cfg(unix)]
        {
            let link = tmp.path().join("cts_link");
            std::os::unix::fs::symlink(&sub, &link).unwrap();
            assert_eq!(
                find_android_repo_top(&link).unwrap(),
                normalize_canonical_path(ws.canonicalize().unwrap())
            );
        }
    }

    #[test]
    fn inspect_repo_project_handles_unborn_no_remotes_head_file_and_deref_tags() {
        let tmp = tempfile::tempdir().unwrap();
        let cancel = LfsCancelToken::new();

        // 1. Newly initialized repo with unborn HEAD and no commits/remotes.
        let unborn = tmp.path().join("unborn");
        fs::create_dir_all(&unborn).unwrap();
        run_git(&unborn, &["init", "-q", "-b", "main"]);
        let st_clean = inspect_repo_project(tmp.path(), Path::new("unborn"), &cancel).unwrap();
        assert_eq!(st_clean.error, None);
        assert!(!st_clean.is_changed());
        assert_eq!(st_clean.branch.as_deref(), Some("main"));

        fs::write(unborn.join("draft.txt"), "hello\n").unwrap();
        let st_dirty = inspect_repo_project(tmp.path(), Path::new("unborn"), &cancel).unwrap();
        assert_eq!(st_dirty.error, None);
        assert!(st_dirty.is_changed());
        assert_eq!(st_dirty.dirty_files, 1);

        // 2. Repo with commits and no remotes: HEAD is not at any remote ref.
        run_git(&unborn, &["config", "user.email", "dev@example.com"]);
        run_git(&unborn, &["config", "user.name", "Dev"]);
        run_git(&unborn, &["add", "draft.txt"]);
        run_git(&unborn, &["commit", "-q", "-m", "first"]);
        let st_no_remote = inspect_repo_project(tmp.path(), Path::new("unborn"), &cancel).unwrap();
        assert!(st_no_remote.head_not_remote);
        assert_eq!(st_no_remote.local_commits, 1);

        // 3. Repo with a file literally named `HEAD` and a local commit ahead of remote.
        let head_file_root = tmp.path().join("head_file_case");
        fs::create_dir_all(&head_file_root).unwrap();
        init_repo_with_remote(&head_file_root);
        let proj = head_file_root.join("proj");
        fs::write(proj.join("HEAD"), "not a ref\n").unwrap();
        run_git(&proj, &["add", "HEAD"]);
        run_git(&proj, &["commit", "-q", "-m", "add file named HEAD"]);
        let st_head_file =
            inspect_repo_project(&head_file_root, Path::new("proj"), &cancel).unwrap();
        assert!(st_head_file.head_not_remote);
        assert_eq!(st_head_file.local_commits, 1);

        // 4. Annotated tag dereference (`^{}`) under refs/remotes/ counts as a matching remote SHA.
        let deref_refs = "cccccccccccccccccccccccccccccccccccccccc HEAD\n\
             1111111111111111111111111111111111111111 refs/remotes/origin/rel\n\
             cccccccccccccccccccccccccccccccccccccccc refs/remotes/origin/rel^{}\n";
        assert!(!parse_show_ref_head_remote(deref_refs).1);
    }

    #[test]
    fn preview_handles_exact_line_boundary_notice_and_large_stderr() {
        // Exact 60-line byte-truncated status still emits a single truncation footer.
        let sixty_lines = (0..MAX_STATUS_PREVIEW_LINES)
            .map(|i| format!(" M file_{i}.txt"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut out_exact = String::new();
        append_status_preview_lines(&mut out_exact, &sixty_lines, true);
        assert_eq!(out_exact.matches("... (status truncated)").count(), 1);

        // Over-limit status emits the truncation footer only once even when byte-truncated.
        let sixty_two_lines = format!("{sixty_lines}\n M extra1.txt\n M extra2.txt");
        let mut out_over = String::new();
        append_status_preview_lines(&mut out_over, &sixty_two_lines, true);
        assert_eq!(out_over.matches("... (status truncated)").count(), 1);

        // Detached older HEAD preview shows the notice and cyan Recent commits header.
        let tmp = tempfile::tempdir().unwrap();
        init_repo_with_remote(tmp.path());
        let proj = tmp.path().join("proj");
        let preview = build_repo_project_preview(&proj, true, 0);
        assert!(preview.contains("HEAD does not match any remote ref"));
        assert!(preview.contains("\x1b[36mRecent commits:\x1b[0m"));

        // Draining >64 KiB of stderr while reading stdout completes without deadlocking,
        // and stdout exceeding `max_bytes` truncates cleanly.
        #[cfg(unix)]
        {
            let mut big_stderr = Command::new("/bin/sh");
            big_stderr.args([
                "-c",
                "dd if=/dev/zero bs=1024 count=96 2>/dev/null | tr '\\0' 'e' >&2; echo ok_stdout",
            ]);
            let (out, truncated) = run_command_bounded_stdout(&mut big_stderr, 1024).unwrap();
            assert!(!truncated);
            assert_eq!(out.trim(), "ok_stdout");

            let mut big_stdout = Command::new("/bin/sh");
            big_stdout.args([
                "-c",
                "dd if=/dev/zero bs=1024 count=32 2>/dev/null | tr '\\0' 'a'",
            ]);
            let (out, truncated) = run_command_bounded_stdout(&mut big_stdout, 512).unwrap();
            assert!(truncated);
            assert_eq!(out.len(), 512);
        }
    }

    #[cfg(unix)]
    #[test]
    fn spawn_repo_scan_handles_error_empty_and_cancellation() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let top = tmp.path().join("ws");
        fs::create_dir_all(top.join(".repo")).unwrap();

        let make_script = |name: &str, body: &str| -> OsString {
            let path = tmp.path().join(name);
            fs::write(&path, body).unwrap();
            let mut perms = fs::metadata(&path).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&path, perms).unwrap();
            path.into_os_string()
        };

        // 1. Non-zero exit emits `RepoScanEvent::Error`.
        let fail_bin = make_script("fail-repo", "#!/bin/sh\necho 'manifest broken' >&2\nexit 1\n");
        let handle = spawn_repo_scan_with_bin(crate::RepaintNotifier::new(), top.clone(), fail_bin);
        match handle.rx.recv_timeout(Duration::from_secs(5)).unwrap() {
            RepoScanEvent::Error(msg) => assert!(msg.contains("manifest broken")),
            _ => panic!("expected RepoScanEvent::Error"),
        }

        // 2. Empty `repo list -p` emits empty `ProjectsListed` followed by `Finished`.
        let empty_bin = make_script("empty-repo", "#!/bin/sh\nexit 0\n");
        let handle = spawn_repo_scan_with_bin(crate::RepaintNotifier::new(), top.clone(), empty_bin);
        match handle.rx.recv_timeout(Duration::from_secs(5)).unwrap() {
            RepoScanEvent::ProjectsListed { paths } => assert!(paths.is_empty()),
            _ => panic!("expected empty ProjectsListed"),
        }
        assert!(matches!(
            handle.rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            RepoScanEvent::Finished { .. }
        ));

        // 3. Cancelling a slow `repo` subprocess unblocks promptly and disconnects the channel.
        let slow_bin = make_script("slow-repo", "#!/bin/sh\nsleep 30\n");
        let handle = spawn_repo_scan_with_bin(crate::RepaintNotifier::new(), top.clone(), slow_bin);
        let start = Instant::now();
        handle.cancel();
        assert!(handle.rx.recv_timeout(Duration::from_secs(5)).is_err());
        assert!(start.elapsed() < Duration::from_secs(5));
    }
}
