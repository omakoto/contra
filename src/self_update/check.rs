use std::env;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::git_vcs::{
    configure_isolated_process_group, finish_stderr, sanitize_git_env, spawn_stderr_collector,
    LfsCancelToken, SUBPROCESS_STDERR_CAP, SUBPROCESS_STDERR_DRAIN_WAIT,
};
use crate::text_buf::write_file_atomic;
use crate::RepaintNotifier;

use super::{build_info, normalize_hex_commit, BuildInfo, REPO_URL};

/// Automatic startup update checks reuse a cached remote HEAD for 24 hours.
pub const UPDATE_CHECK_CACHE_TTL_SECS: u64 = 24 * 60 * 60;
/// Failed automatic startup update checks back off for 15 minutes so offline
/// sessions do not repeatedly hang on network timeouts.
const UPDATE_CHECK_FAILURE_BACKOFF_SECS: u64 = 15 * 60;
pub(crate) const BACKGROUND_CHECK_TIMEOUT: Duration = Duration::from_secs(10);
pub(crate) const MANUAL_CHECK_TIMEOUT: Duration = Duration::from_secs(15);
const POLL_INTERVAL: Duration = Duration::from_millis(25);
const STDOUT_CAP: usize = 16 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdateCheckOutcome {
    UpToDate {
        current_commit: String,
        remote_commit: String,
    },
    /// Local build commit has a newer committer timestamp than the remote HEAD
    /// (for example unpushed local commits).
    LocalNewer {
        current_commit: String,
        remote_commit: String,
        current_dirty: bool,
    },
    UpdateAvailable {
        current_commit: String,
        remote_commit: String,
        current_dirty: bool,
    },
    /// Built without Git metadata (for example from a source archive).
    UnknownCurrentCommit {
        remote_commit: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteHeadCommit {
    pub commit: String,
    pub commit_timestamp: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateCheckCache {
    pub checked_at_unix: u64,
    pub remote_commit: String,
    #[serde(default)]
    pub remote_commit_timestamp: Option<i64>,
}

impl UpdateCheckCache {
    pub fn is_fresh(&self, now_unix: u64, ttl_secs: u64) -> bool {
        now_unix >= self.checked_at_unix && now_unix - self.checked_at_unix < ttl_secs
    }
}

pub enum StartupUpdateCheck {
    Disabled,
    Cached(UpdateCheckOutcome),
    Pending(UpdateCheckHandle),
}

pub struct UpdateCheckHandle {
    rx: Receiver<Result<UpdateCheckOutcome, String>>,
    cancel: Arc<LfsCancelToken>,
}

impl UpdateCheckHandle {
    pub fn try_recv(&self) -> Result<Result<UpdateCheckOutcome, String>, mpsc::TryRecvError> {
        self.rx.try_recv()
    }

    #[cfg(test)]
    pub(crate) fn dummy_pending() -> (Self, mpsc::Sender<Result<UpdateCheckOutcome, String>>) {
        let (tx, rx) = mpsc::channel();
        (
            Self {
                rx,
                cancel: Arc::new(LfsCancelToken::new()),
            },
            tx,
        )
    }
}

impl Drop for UpdateCheckHandle {
    fn drop(&mut self) {
        // Cancel asynchronously without joining so dropping on the UI thread
        // never blocks on subprocess termination or pipe draining.
        self.cancel.cancel();
    }
}

pub(crate) fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn update_check_cache_path() -> Option<PathBuf> {
    update_check_cache_path_from(
        env::var_os("XDG_CACHE_HOME").as_deref(),
        env::var_os("LOCALAPPDATA").as_deref(),
        env::var_os("HOME").as_deref(),
    )
}

fn update_check_cache_path_from(
    xdg_cache: Option<&OsStr>,
    local_app_data: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Option<PathBuf> {
    let base = xdg_cache
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| {
            if cfg!(windows) {
                local_app_data.map(PathBuf::from).filter(|p| p.is_absolute())
            } else {
                None
            }
        })
        .or_else(|| {
            home.map(PathBuf::from)
                .filter(|p| p.is_absolute())
                .map(|p| p.join(".cache"))
        })?;
    Some(base.join("contra").join("update-check.json"))
}

pub fn load_cache_from_path(path: &Path) -> Option<UpdateCheckCache> {
    let content = fs::read_to_string(path).ok()?;
    let mut cache: UpdateCheckCache = serde_json::from_str(&content).ok()?;
    cache.remote_commit = normalize_hex_commit(&cache.remote_commit, 40, 64)?;
    Some(cache)
}

pub fn save_cache_to_path(path: &Path, cache: &UpdateCheckCache) -> io::Result<()> {
    use io::Write as _;
    write_file_atomic(path, true, |writer| {
        serde_json::to_writer_pretty(&mut *writer, cache)?;
        writer.write_all(b"\n")
    })
}

/// Removes the cached update check file and any failure backoff marker so the
/// next launch performs a fresh check rather than reusing stale state.
pub fn invalidate_cache() {
    if let Some(path) = update_check_cache_path() {
        let _ = invalidate_cache_at_path(&path);
        clear_failure_backoff(&path);
    }
}

fn update_check_backoff_path(cache_path: &Path) -> PathBuf {
    cache_path.with_file_name("update-check-backoff.json")
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct UpdateCheckFailureBackoff {
    failed_at_unix: u64,
}

fn is_in_failure_backoff(cache_path: &Path, now_unix: u64) -> bool {
    let path = update_check_backoff_path(cache_path);
    let Ok(content) = fs::read_to_string(&path) else {
        return false;
    };
    let Ok(record) = serde_json::from_str::<UpdateCheckFailureBackoff>(&content) else {
        return false;
    };
    now_unix >= record.failed_at_unix
        && now_unix - record.failed_at_unix < UPDATE_CHECK_FAILURE_BACKOFF_SECS
}

fn record_failure_backoff(cache_path: &Path, now_unix: u64) {
    use io::Write as _;
    let path = update_check_backoff_path(cache_path);
    let record = UpdateCheckFailureBackoff {
        failed_at_unix: now_unix,
    };
    let _ = write_file_atomic(&path, true, |writer| {
        serde_json::to_writer(&mut *writer, &record)?;
        writer.write_all(b"\n")
    });
}

fn clear_failure_backoff(cache_path: &Path) {
    let _ = invalidate_cache_at_path(&update_check_backoff_path(cache_path));
}

pub fn invalidate_cache_at_path(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

fn commits_match(current: &str, remote: &str) -> bool {
    if current.len() == remote.len() {
        current == remote
    } else if current.len() >= 7 && current.len() < remote.len() {
        remote.starts_with(current)
    } else {
        false
    }
}

/// Evaluates whether the running build matches `remote_commit`, or is newer
/// than the remote HEAD based on committer timestamps.
/// Supports full SHA equality as well as short-prefix matching when a Cargo
/// git checkout provided only a 7+ character revision directory name.
pub fn evaluate_commit_match(
    info: &BuildInfo,
    remote_commit: &str,
    remote_commit_timestamp: Option<i64>,
) -> UpdateCheckOutcome {
    let remote = remote_commit.to_ascii_lowercase();
    let Some(raw_current) = info.commit else {
        return UpdateCheckOutcome::UnknownCurrentCommit {
            remote_commit: remote,
        };
    };
    let current = raw_current.to_ascii_lowercase();
    if commits_match(&current, &remote) {
        return UpdateCheckOutcome::UpToDate {
            current_commit: current,
            remote_commit: remote,
        };
    }
    if let (Some(current_ts), Some(remote_ts)) = (info.commit_timestamp, remote_commit_timestamp) {
        if current_ts > remote_ts {
            return UpdateCheckOutcome::LocalNewer {
                current_commit: current,
                remote_commit: remote,
                current_dirty: info.dirty,
            };
        }
    }
    UpdateCheckOutcome::UpdateAvailable {
        current_commit: current,
        remote_commit: remote,
        current_dirty: info.dirty,
    }
}

/// Parses `git log -1 --no-patch --format=%H%n%ct` stdout into a commit hash
/// and Unix committer timestamp.
pub fn parse_commit_and_timestamp(stdout: &str) -> Result<RemoteHeadCommit, String> {
    let mut lines = stdout.lines().map(str::trim).filter(|l| !l.is_empty());
    let Some(raw_sha) = lines.next() else {
        return Err("Remote commit metadata did not include a commit hash.".into());
    };
    let Some(commit) = normalize_hex_commit(raw_sha, 40, 64) else {
        return Err(format!(
            "Remote commit metadata contained an invalid commit hash: {raw_sha}"
        ));
    };
    let Some(raw_ts) = lines.next() else {
        return Err("Remote commit metadata did not include a committer timestamp.".into());
    };
    let commit_timestamp = raw_ts.parse::<i64>().map_err(|_| {
        format!("Remote commit metadata contained an invalid committer timestamp: {raw_ts}")
    })?;
    Ok(RemoteHeadCommit {
        commit,
        commit_timestamp,
    })
}

/// Parses `git ls-remote <repo> HEAD` stdout and returns the lowercase commit SHA.
pub fn parse_ls_remote_head(stdout: &str) -> Result<String, String> {
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let Some(sha) = parts.next() else {
            continue;
        };
        let Some(reference) = parts.next() else {
            continue;
        };
        if reference == "HEAD" {
            if let Some(normalized) = normalize_hex_commit(sha, 40, 64) {
                return Ok(normalized);
            }
            return Err(format!(
                "Remote repository returned an invalid HEAD commit hash: {sha}"
            ));
        }
    }
    Err("Remote repository did not advertise a HEAD commit.".into())
}

fn spawn_bounded_reader<R: Read + Send + 'static>(
    mut reader: R,
    cap: usize,
) -> Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    if buf.len() < cap {
                        let keep = (cap - buf.len()).min(n);
                        buf.extend_from_slice(&chunk[..keep]);
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        let _ = tx.send(buf);
    });
    rx
}

static TEMP_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

const TEMP_DIR_PREFIX: &str = "contra-update-check-";
const STALE_TEMP_DIR_AGE: Duration = Duration::from_secs(60 * 60);

/// Lazily removes abandoned `contra-update-check-*` temp dirs older than an
/// hour (for example from a prior process that exited mid-check).
fn sweep_stale_temp_dirs(base: &Path) {
    let Ok(entries) = fs::read_dir(base) else {
        return;
    };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !name.starts_with(TEMP_DIR_PREFIX) {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.file_type().is_dir() {
            continue;
        }
        let is_stale = meta
            .modified()
            .ok()
            .and_then(|m| now.duration_since(m).ok())
            .is_some_and(|age| age >= STALE_TEMP_DIR_AGE);
        if is_stale && fs::remove_dir_all(&path).is_err() {
            clear_readonly_recursive(&path);
            let _ = fs::remove_dir_all(&path);
        }
    }
}

/// Owned temporary bare repository directory cleaned up automatically on drop.
struct TempBareRepo {
    path: PathBuf,
}

impl TempBareRepo {
    fn create() -> Result<Self, String> {
        let raw_base = env::temp_dir();
        let base = if raw_base.is_absolute() {
            raw_base
        } else if let Ok(cwd) = env::current_dir() {
            cwd.join(raw_base)
        } else {
            raw_base
        };
        sweep_stale_temp_dirs(&base);
        let pid = std::process::id();
        for _ in 0..64 {
            let seq = TEMP_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.subsec_nanos())
                .unwrap_or(0);
            let candidate = base.join(format!("{TEMP_DIR_PREFIX}{pid}-{seq}-{nanos}"));
            let mut builder = fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt as _;
                builder.mode(0o700);
            }
            match builder.create(&candidate) {
                Ok(()) => {
                    let canonical = fs::canonicalize(&candidate)
                        .map(crate::git_vcs::normalize_canonical_path)
                        .unwrap_or(candidate);
                    return Ok(Self { path: canonical });
                }
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(err) => {
                    return Err(format!(
                        "Failed to create temporary directory for update check: {err}"
                    ));
                }
            }
        }
        Err("Failed to allocate a unique temporary directory for update check.".into())
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

fn clear_readonly_recursive(path: &Path) {
    let Ok(entries) = fs::read_dir(path) else {
        return;
    };
    for entry in entries.flatten() {
        let entry_path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            clear_readonly_recursive(&entry_path);
        }
        if let Ok(meta) = fs::symlink_metadata(&entry_path) {
            let mut perms = meta.permissions();
            if perms.readonly() {
                #[allow(clippy::permissions_set_readonly_false)]
                perms.set_readonly(false);
                let _ = fs::set_permissions(&entry_path, perms);
            }
        }
    }
}

impl Drop for TempBareRepo {
    fn drop(&mut self) {
        if fs::remove_dir_all(&self.path).is_err() {
            // Git writes loose objects and packfiles read-only, which prevents
            // `remove_dir_all` from deleting them on Windows until cleared.
            clear_readonly_recursive(&self.path);
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

struct GitCommandOutput {
    status: ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

fn format_git_failure(action: &str, status: ExitStatus, stderr_bytes: &[u8]) -> String {
    let stderr_text = String::from_utf8_lossy(stderr_bytes);
    let detail = stderr_text.trim();
    if detail.is_empty() {
        format!("`{action}` failed ({status}).")
    } else {
        format!("`{action}` failed: {detail}")
    }
}

fn format_timeout_error(reported_timeout: Duration, target: Option<&str>, action: &str) -> String {
    match target {
        Some(url) => format!(
            "Timed out after {}s checking {url}.",
            reported_timeout.as_secs()
        ),
        None => format!(
            "Timed out after {}s running `{action}`.",
            reported_timeout.as_secs()
        ),
    }
}

fn remaining_timeout(
    deadline: Instant,
    total_timeout: Duration,
    target: Option<&str>,
    action: &str,
) -> Result<Duration, String> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(format_timeout_error(total_timeout, target, action));
    }
    Ok(remaining)
}

fn run_git_with_timeout(
    cwd: &Path,
    args: &[&str],
    timeout: Duration,
    reported_timeout: Duration,
    cancel: &LfsCancelToken,
    action: &str,
    timeout_target: Option<&str>,
) -> Result<GitCommandOutput, String> {
    if cancel.is_cancelled() {
        return Err("Update check cancelled.".into());
    }

    let mut cmd = Command::new("git");
    sanitize_git_env(&mut cmd);
    // Run inside an owned temporary directory with GIT_CEILING_DIRECTORIES so
    // Git never discovers or executes `.git/config` from `contra`'s launch cwd.
    cmd.current_dir(cwd);
    if let Some(ceiling) = cwd.parent().filter(|p| p.is_absolute()) {
        cmd.env("GIT_CEILING_DIRECTORIES", ceiling);
    }
    cmd.env("GIT_TERMINAL_PROMPT", "0")
        .env("SSH_ASKPASS_REQUIRE", "never")
        .env("GCM_INTERACTIVE", "never")
        .env_remove("GIT_ASKPASS")
        .env_remove("SSH_ASKPASS")
        .args([
            "-c",
            "credential.helper=",
            "-c",
            "core.askPass=",
            "-c",
            "protocol.allow=never",
            "-c",
            "protocol.https.allow=always",
            "-c",
            "protocol.ssh.allow=always",
        ]);
    #[cfg(test)]
    cmd.args(["-c", "protocol.file.allow=always"]);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_isolated_process_group(&mut cmd);

    let mut child = cmd.spawn().map_err(|err| {
        if err.kind() == io::ErrorKind::NotFound && cwd.is_dir() {
            "Failed to run `git` (not found in PATH).".into()
        } else {
            format!("Failed to run `{action}`: {err}")
        }
    })?;

    if !cancel.register_pid(child.id()) {
        cancel.terminate_and_clear(&mut child);
        return Err("Update check cancelled.".into());
    }

    let stdout_handle = child
        .stdout
        .take()
        .map(|out| spawn_bounded_reader(out, STDOUT_CAP));
    let stderr_handle = child
        .stderr
        .take()
        .and_then(|err| spawn_stderr_collector(err, SUBPROCESS_STDERR_CAP));

    let started = Instant::now();
    let status = loop {
        if cancel.is_cancelled() {
            cancel.terminate_and_clear(&mut child);
            return Err("Update check cancelled.".into());
        }
        match cancel.try_wait_and_clear(&mut child) {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if started.elapsed() >= timeout {
                    cancel.terminate_and_clear(&mut child);
                    return Err(format_timeout_error(reported_timeout, timeout_target, action));
                }
                thread::sleep(POLL_INTERVAL);
            }
            Err(err) => {
                cancel.terminate_and_clear(&mut child);
                return Err(format!("Failed while waiting for `{action}`: {err}"));
            }
        }
    };

    let drain_deadline = Instant::now() + SUBPROCESS_STDERR_DRAIN_WAIT;
    let stdout = stdout_handle
        .and_then(|rx| {
            let rem = drain_deadline.saturating_duration_since(Instant::now());
            rx.recv_timeout(rem).ok()
        })
        .unwrap_or_default();
    let stderr_rem = drain_deadline.saturating_duration_since(Instant::now());
    let stderr = finish_stderr(stderr_handle, SUBPROCESS_STDERR_CAP, stderr_rem);

    Ok(GitCommandOutput {
        status,
        stdout,
        stderr,
    })
}

fn fetch_remote_head_in_dir(
    work_dir: &Path,
    repo_url: &str,
    timeout: Duration,
    reported_timeout: Duration,
    cancel: &LfsCancelToken,
) -> Result<String, String> {
    let output = run_git_with_timeout(
        work_dir,
        &[
            "-c",
            "credential.helper=",
            "ls-remote",
            "--",
            repo_url,
            "HEAD",
        ],
        timeout,
        reported_timeout,
        cancel,
        "git ls-remote",
        Some(repo_url),
    )?;

    if !output.status.success() {
        return Err(format_git_failure(
            "git ls-remote",
            output.status,
            &output.stderr,
        ));
    }

    let stdout_text = String::from_utf8_lossy(&output.stdout);
    parse_ls_remote_head(&stdout_text)
}

/// Runs `git ls-remote -- <repo_url> HEAD` in an isolated temporary directory
/// with non-interactive settings, process-group isolation, cancellation, and a
/// hard timeout.
#[cfg(test)]
pub fn fetch_remote_head(
    repo_url: &str,
    timeout: Duration,
    cancel: &LfsCancelToken,
) -> Result<String, String> {
    let scratch = TempBareRepo::create()?;
    fetch_remote_head_in_dir(scratch.path(), repo_url, timeout, timeout, cancel)
}

fn is_filter_unsupported_error(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("filter") || lower.contains("unknown option")
}

fn init_bare_repo_in(
    repo: &TempBareRepo,
    deadline: Instant,
    total_timeout: Duration,
    repo_url: &str,
    cancel: &LfsCancelToken,
) -> Result<(), String> {
    if cancel.is_cancelled() {
        return Err("Update check cancelled.".into());
    }
    let remaining = remaining_timeout(deadline, total_timeout, Some(repo_url), "git init")?;
    let init_out = run_git_with_timeout(
        repo.path(),
        &[
            "-c",
            "init.defaultBranch=main",
            "-c",
            "core.hooksPath=hooks",
            "init",
            "--bare",
            "--quiet",
            "--template=",
        ],
        remaining,
        total_timeout,
        cancel,
        "git init",
        Some(repo_url),
    )?;
    if !init_out.status.success() {
        return Err(format_git_failure(
            "git init",
            init_out.status,
            &init_out.stderr,
        ));
    }
    Ok(())
}

fn init_temp_bare_repo(
    deadline: Instant,
    total_timeout: Duration,
    repo_url: &str,
    cancel: &LfsCancelToken,
) -> Result<TempBareRepo, String> {
    let repo = TempBareRepo::create()?;
    init_bare_repo_in(&repo, deadline, total_timeout, repo_url, cancel)?;
    Ok(repo)
}

fn fetch_head_into_bare_repo(
    repo: &TempBareRepo,
    repo_url: &str,
    filter: Option<&str>,
    deadline: Instant,
    total_timeout: Duration,
    cancel: &LfsCancelToken,
) -> Result<GitCommandOutput, String> {
    let remaining = remaining_timeout(deadline, total_timeout, Some(repo_url), "git fetch")?;
    let mut args = vec![
        "-c",
        "credential.helper=",
        "-c",
        "protocol.version=2",
        "-c",
        "core.hooksPath=hooks",
        "fetch",
        "--depth=1",
    ];
    if let Some(filter_arg) = filter {
        args.push(filter_arg);
    }
    args.extend([
        "--no-tags",
        "--no-recurse-submodules",
        "--quiet",
        "--",
        repo_url,
        "HEAD",
    ]);
    run_git_with_timeout(
        repo.path(),
        &args,
        remaining,
        total_timeout,
        cancel,
        "git fetch",
        Some(repo_url),
    )
}

/// Fetches only the remote HEAD commit object into a temporary bare repository
/// (`--depth=1 --filter=tree:0`, falling back to `--filter=blob:none` and then
/// `--depth=1` if filtering is rejected) and extracts its commit hash and
/// committer Unix timestamp.
#[cfg(test)]
pub fn fetch_remote_head_with_timestamp(
    repo_url: &str,
    timeout: Duration,
    cancel: &LfsCancelToken,
) -> Result<RemoteHeadCommit, String> {
    let scratch = TempBareRepo::create()?;
    fetch_remote_head_with_timestamp_until(
        scratch,
        repo_url,
        Instant::now() + timeout,
        timeout,
        cancel,
    )
}

fn fetch_remote_head_with_timestamp_until(
    mut repo: TempBareRepo,
    repo_url: &str,
    deadline: Instant,
    reported_timeout: Duration,
    cancel: &LfsCancelToken,
) -> Result<RemoteHeadCommit, String> {
    init_bare_repo_in(&repo, deadline, reported_timeout, repo_url, cancel)?;
    let filter_attempts = [Some("--filter=tree:0"), Some("--filter=blob:none"), None];
    let mut last_err: Option<String> = None;
    for (idx, filter) in filter_attempts.iter().enumerate() {
        if idx > 0 {
            repo = init_temp_bare_repo(deadline, reported_timeout, repo_url, cancel)?;
        }
        let fetch_out = fetch_head_into_bare_repo(
            &repo,
            repo_url,
            *filter,
            deadline,
            reported_timeout,
            cancel,
        )?;
        if fetch_out.status.success() {
            last_err = None;
            break;
        }
        let stderr_text = String::from_utf8_lossy(&fetch_out.stderr);
        let can_retry =
            filter.is_some() && is_filter_unsupported_error(&stderr_text) && !cancel.is_cancelled();
        if !can_retry {
            return Err(format_git_failure(
                "git fetch",
                fetch_out.status,
                &fetch_out.stderr,
            ));
        }
        last_err = Some(format_git_failure(
            "git fetch",
            fetch_out.status,
            &fetch_out.stderr,
        ));
    }
    if let Some(err) = last_err {
        return Err(err);
    }

    let remaining = remaining_timeout(deadline, reported_timeout, Some(repo_url), "git log")?;
    let log_out = run_git_with_timeout(
        repo.path(),
        &[
            "-c",
            "promisor.quiet=true",
            "log",
            "-1",
            "--no-patch",
            "--no-show-signature",
            "--format=%H%n%ct",
            "FETCH_HEAD",
        ],
        remaining,
        reported_timeout,
        cancel,
        "git log",
        Some(repo_url),
    )?;
    if !log_out.status.success() {
        return Err(format_git_failure(
            "git log",
            log_out.status,
            &log_out.stderr,
        ));
    }

    let stdout_text = String::from_utf8_lossy(&log_out.stdout);
    parse_commit_and_timestamp(&stdout_text)
}

fn check_for_update_now_with(
    repo_url: &str,
    info: &BuildInfo,
    cache_path: Option<&Path>,
    timeout: Duration,
    cancel: &LfsCancelToken,
) -> Result<UpdateCheckOutcome, String> {
    let deadline = Instant::now() + timeout;
    let scratch = TempBareRepo::create()?;
    let may_need_stage2 = info.commit.is_some() && info.commit_timestamp.is_some();
    // Reserve half the timeout budget for stage 2 (`git fetch`) when a commit
    // timestamp comparison may be needed, so a slow `ls-remote` cannot starve it.
    let stage1_timeout = if may_need_stage2 {
        (timeout / 2).max(Duration::from_secs(1)).min(timeout)
    } else {
        timeout
    };
    let ls_remote_commit = match fetch_remote_head_in_dir(
        scratch.path(),
        repo_url,
        stage1_timeout,
        stage1_timeout,
        cancel,
    ) {
            Ok(commit) => commit,
            Err(err) => {
                if !cancel.is_cancelled() {
                    if let Some(path) = cache_path {
                        record_failure_backoff(path, now_unix_secs());
                    }
                }
                return Err(err);
            }
        };

    let current_lower = info.commit.map(|c| c.to_ascii_lowercase());
    let matched_exact = current_lower
        .as_deref()
        .is_some_and(|cur| cur == ls_remote_commit);
    let matched = current_lower
        .as_deref()
        .is_some_and(|cur| commits_match(cur, &ls_remote_commit));

    let (remote_commit, remote_commit_timestamp) = if matched {
        // When the remote HEAD matches the running commit exactly, reuse the
        // local build's committer timestamp without a second network round trip.
        let ts = if matched_exact {
            info.commit_timestamp
        } else {
            None
        };
        (ls_remote_commit, ts)
    } else if may_need_stage2 {
        // Only fetch the remote HEAD commit object when hashes differ and the
        // running build has a commit timestamp to compare against.
        let fetched = match fetch_remote_head_with_timestamp_until(
            scratch, repo_url, deadline, timeout, cancel,
        ) {
            Ok(fetched) => fetched,
            Err(err) => {
                if !cancel.is_cancelled() {
                    if let Some(path) = cache_path {
                        record_failure_backoff(path, now_unix_secs());
                    }
                }
                return Err(err);
            }
        };
        (fetched.commit, Some(fetched.commit_timestamp))
    } else {
        (ls_remote_commit, None)
    };

    if let Some(path) = cache_path {
        clear_failure_backoff(path);
        let cache = UpdateCheckCache {
            checked_at_unix: now_unix_secs(),
            remote_commit: remote_commit.clone(),
            remote_commit_timestamp,
        };
        let _ = save_cache_to_path(path, &cache);
    }
    Ok(evaluate_commit_match(
        info,
        &remote_commit,
        remote_commit_timestamp,
    ))
}

/// Performs a live remote check, updates the on-disk cache on success, and
/// evaluates the result against the current binary's build metadata.
pub fn check_for_update_now(
    timeout: Duration,
    cancel: &LfsCancelToken,
) -> Result<UpdateCheckOutcome, String> {
    let cache_path = update_check_cache_path();
    check_for_update_now_with(
        REPO_URL,
        &build_info(),
        cache_path.as_deref(),
        timeout,
        cancel,
    )
}

/// Spawns a background update check that wakes `notifier` when complete.
pub fn spawn_update_check(notifier: RepaintNotifier, timeout: Duration) -> UpdateCheckHandle {
    let (tx, rx) = mpsc::channel();
    let cancel = Arc::new(LfsCancelToken::new());
    let worker_cancel = Arc::clone(&cancel);
    thread::spawn(move || {
        let result = check_for_update_now(timeout, &worker_cancel);
        let _ = tx.send(result);
        notifier.request_repaint();
    });
    UpdateCheckHandle { rx, cancel }
}

fn cache_can_evaluate(info: &BuildInfo, cache: &UpdateCheckCache) -> bool {
    let Some(raw_current) = info.commit else {
        return true;
    };
    let current = raw_current.to_ascii_lowercase();
    if commits_match(&current, &cache.remote_commit) {
        return true;
    }
    // Require a cached remote timestamp whenever the local build carries one so
    // an older timestamp-less cache cannot misclassify a newer local build.
    info.commit_timestamp.is_none() || cache.remote_commit_timestamp.is_some()
}

fn try_evaluate_cached_check(
    info: &BuildInfo,
    cache_path: &Path,
    now_unix: u64,
) -> Option<UpdateCheckOutcome> {
    let cache = load_cache_from_path(cache_path)?;
    if !cache.is_fresh(now_unix, UPDATE_CHECK_CACHE_TTL_SECS) || !cache_can_evaluate(info, &cache) {
        return None;
    }
    Some(evaluate_commit_match(
        info,
        &cache.remote_commit,
        cache.remote_commit_timestamp,
    ))
}

/// Starts the startup update check according to `enabled` and the 24h cache.
pub fn start_startup_update_check(enabled: bool, notifier: RepaintNotifier) -> StartupUpdateCheck {
    if !enabled {
        return StartupUpdateCheck::Disabled;
    }
    let now = now_unix_secs();
    let info = build_info();
    if let Some(cache_path) = update_check_cache_path() {
        if let Some(outcome) = try_evaluate_cached_check(&info, &cache_path, now) {
            return StartupUpdateCheck::Cached(outcome);
        }
        if is_in_failure_backoff(&cache_path, now) {
            return StartupUpdateCheck::Disabled;
        }
    }
    StartupUpdateCheck::Pending(spawn_update_check(notifier, BACKGROUND_CHECK_TIMEOUT))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn parse_ls_remote_head_extracts_valid_sha() {
        let sha = "ff3a86d1234567890abcdef1234567890abcdef1";
        let out = format!("{sha}\tHEAD\n");
        assert_eq!(parse_ls_remote_head(&out).unwrap(), sha);

        let upper = format!("{}\tHEAD\r\n", sha.to_ascii_uppercase());
        assert_eq!(parse_ls_remote_head(&upper).unwrap(), sha);
    }

    #[test]
    fn parse_ls_remote_head_rejects_missing_or_malformed_head() {
        assert!(parse_ls_remote_head("").is_err());
        assert!(parse_ls_remote_head("not-a-sha\tHEAD\n").is_err());
        assert!(
            parse_ls_remote_head("ff3a86d1234567890abcdef1234567890abcdef1\trefs/heads/main\n")
                .is_err()
        );
    }

    #[test]
    fn parse_commit_and_timestamp_extracts_sha_and_timestamp() {
        let sha = "ff3a86d1234567890abcdef1234567890abcdef1";
        let parsed = parse_commit_and_timestamp(&format!("{}\n1700000123\n", sha.to_uppercase()))
            .unwrap();
        assert_eq!(
            parsed,
            RemoteHeadCommit {
                commit: sha.into(),
                commit_timestamp: 1_700_000_123,
            }
        );

        assert!(parse_commit_and_timestamp("").is_err());
        assert!(parse_commit_and_timestamp(&format!("{sha}\n")).is_err());
        assert!(parse_commit_and_timestamp(&format!("{sha}\nnot-a-timestamp\n")).is_err());
        assert!(parse_commit_and_timestamp("short\n1700000123\n").is_err());
    }

    #[test]
    fn evaluate_commit_match_handles_exact_prefix_timestamps_and_unknown() {
        let remote = "ff3a86d1234567890abcdef1234567890abcdef1";
        let other = "aa8ee851234567890abcdef1234567890abcdef1";

        let exact = BuildInfo {
            version: "0.9.0",
            commit: Some(remote),
            commit_timestamp: Some(1_700_000_000),
            dirty: false,
        };
        assert_eq!(
            evaluate_commit_match(&exact, remote, Some(1_700_000_000)),
            UpdateCheckOutcome::UpToDate {
                current_commit: remote.into(),
                remote_commit: remote.into(),
            }
        );

        let short_prefix = BuildInfo {
            version: "0.9.0",
            commit: Some("ff3a86d"),
            commit_timestamp: None,
            dirty: false,
        };
        assert_eq!(
            evaluate_commit_match(&short_prefix, remote, None),
            UpdateCheckOutcome::UpToDate {
                current_commit: "ff3a86d".into(),
                remote_commit: remote.into(),
            }
        );

        let older = BuildInfo {
            version: "0.9.0",
            commit: Some(other),
            commit_timestamp: Some(1_700_000_000),
            dirty: true,
        };
        assert_eq!(
            evaluate_commit_match(&older, remote, Some(1_700_000_500)),
            UpdateCheckOutcome::UpdateAvailable {
                current_commit: other.into(),
                remote_commit: remote.into(),
                current_dirty: true,
            }
        );

        // Identical timestamps with different hashes still report an update.
        assert_eq!(
            evaluate_commit_match(&older, remote, Some(1_700_000_000)),
            UpdateCheckOutcome::UpdateAvailable {
                current_commit: other.into(),
                remote_commit: remote.into(),
                current_dirty: true,
            }
        );

        // Missing remote timestamp falls back to hash-only comparison.
        assert_eq!(
            evaluate_commit_match(&older, remote, None),
            UpdateCheckOutcome::UpdateAvailable {
                current_commit: other.into(),
                remote_commit: remote.into(),
                current_dirty: true,
            }
        );

        // Strictly newer local commit is not reported as an update.
        let newer = BuildInfo {
            version: "0.9.0",
            commit: Some(other),
            commit_timestamp: Some(1_700_001_000),
            dirty: true,
        };
        assert_eq!(
            evaluate_commit_match(&newer, remote, Some(1_700_000_500)),
            UpdateCheckOutcome::LocalNewer {
                current_commit: other.into(),
                remote_commit: remote.into(),
                current_dirty: true,
            }
        );

        let unknown = BuildInfo {
            version: "0.9.0",
            commit: None,
            commit_timestamp: None,
            dirty: false,
        };
        assert_eq!(
            evaluate_commit_match(&unknown, remote, Some(1_700_000_500)),
            UpdateCheckOutcome::UnknownCurrentCommit {
                remote_commit: remote.into(),
            }
        );
    }

    #[test]
    fn cache_round_trip_freshness_and_legacy_upgrade() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("contra").join("update-check.json");
        let remote = "ff3a86d1234567890abcdef1234567890abcdef1";
        let local_newer_sha = "aa8ee851234567890abcdef1234567890abcdef1";
        let cache = UpdateCheckCache {
            checked_at_unix: 1_700_000_000,
            remote_commit: remote.into(),
            remote_commit_timestamp: Some(1_700_000_100),
        };
        save_cache_to_path(&path, &cache).unwrap();
        let loaded = load_cache_from_path(&path).unwrap();
        assert_eq!(loaded, cache);

        assert!(loaded.is_fresh(1_700_000_000, UPDATE_CHECK_CACHE_TTL_SECS));
        assert!(loaded.is_fresh(
            1_700_000_000 + UPDATE_CHECK_CACHE_TTL_SECS - 1,
            UPDATE_CHECK_CACHE_TTL_SECS
        ));
        assert!(!loaded.is_fresh(
            1_700_000_000 + UPDATE_CHECK_CACHE_TTL_SECS,
            UPDATE_CHECK_CACHE_TTL_SECS
        ));
        // Clock moving backwards invalidates cache rather than underflowing.
        assert!(!loaded.is_fresh(1_699_999_999, UPDATE_CHECK_CACHE_TTL_SECS));

        let newer_build = BuildInfo {
            version: "0.9.0",
            commit: Some(local_newer_sha),
            commit_timestamp: Some(1_700_000_900),
            dirty: false,
        };
        assert_eq!(
            try_evaluate_cached_check(&newer_build, &path, 1_700_000_500),
            Some(UpdateCheckOutcome::LocalNewer {
                current_commit: local_newer_sha.into(),
                remote_commit: remote.into(),
                current_dirty: false,
            })
        );

        // A legacy cache without `remote_commit_timestamp` still satisfies an
        // exact SHA match, but triggers a fresh check when hashes differ and
        // the running build has a commit timestamp.
        fs::write(
            &path,
            format!(r#"{{"checked_at_unix": 1700000000, "remote_commit": "{remote}"}}"#),
        )
        .unwrap();
        let legacy = load_cache_from_path(&path).unwrap();
        assert_eq!(legacy.remote_commit_timestamp, None);
        assert_eq!(
            try_evaluate_cached_check(&newer_build, &path, 1_700_000_500),
            None
        );
        let matching_build = BuildInfo {
            version: "0.9.0",
            commit: Some(remote),
            commit_timestamp: Some(1_700_000_100),
            dirty: false,
        };
        assert_eq!(
            try_evaluate_cached_check(&matching_build, &path, 1_700_000_500),
            Some(UpdateCheckOutcome::UpToDate {
                current_commit: remote.into(),
                remote_commit: remote.into(),
            })
        );

        // Invalidating removes the file and is idempotent when already absent.
        invalidate_cache_at_path(&path).unwrap();
        assert!(load_cache_from_path(&path).is_none());
        invalidate_cache_at_path(&path).unwrap();
    }

    #[test]
    fn invalid_cache_returns_none() {
        let dir = tempdir().unwrap();
        let bad_json = dir.path().join("bad.json");
        fs::write(&bad_json, "{oops").unwrap();
        assert!(load_cache_from_path(&bad_json).is_none());

        let bad_sha = dir.path().join("bad_sha.json");
        fs::write(
            &bad_sha,
            r#"{"checked_at_unix": 123, "remote_commit": "short"}"#,
        )
        .unwrap();
        assert!(load_cache_from_path(&bad_sha).is_none());
    }

    fn init_test_repo_with_commit(repo: &Path, committer_ts: i64, allow_filter: bool) -> String {
        let run = |args: &[&str]| {
            let status = Command::new("git")
                .arg("-C")
                .arg(repo)
                .args(args)
                .env("GIT_AUTHOR_NAME", "Test")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_NAME", "Test")
                .env("GIT_COMMITTER_EMAIL", "test@example.com")
                .env("GIT_AUTHOR_DATE", format!("{committer_ts} +0000"))
                .env("GIT_COMMITTER_DATE", format!("{committer_ts} +0000"))
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed");
        };
        run(&["init", "-q"]);
        if allow_filter {
            run(&["config", "uploadpack.allowFilter", "true"]);
        }
        fs::write(repo.join("README.md"), "hello\n").unwrap();
        run(&["add", "README.md"]);
        run(&["commit", "-q", "-m", "initial"]);

        let head_out = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap();
        assert!(head_out.status.success());
        String::from_utf8(head_out.stdout)
            .unwrap()
            .trim()
            .to_ascii_lowercase()
    }

    fn path_to_file_url(path: &Path) -> String {
        let normalized = path.to_string_lossy().replace('\\', "/");
        if normalized.starts_with('/') {
            format!("file://{normalized}")
        } else {
            format!("file:///{normalized}")
        }
    }

    #[test]
    fn is_filter_unsupported_error_detects_filter_and_unknown_option_failures() {
        assert!(is_filter_unsupported_error(
            "error: unknown option `filter'"
        ));
        assert!(is_filter_unsupported_error(
            "fatal: invalid filter-spec 'tree:0'"
        ));
        assert!(is_filter_unsupported_error(
            "fatal: filtering not recognized by server"
        ));
        assert!(!is_filter_unsupported_error(
            "fatal: unable to access 'https://github.com/omakoto/contra/': Could not resolve host"
        ));
    }

    #[test]
    fn fetch_remote_head_and_timestamp_work_against_local_git_repos() {
        let remote_ts = 1_700_000_500;
        let cancel = LfsCancelToken::new();

        for allow_filter in [false, true] {
            let dir = tempdir().unwrap();
            let repo = dir.path();
            let expected_sha = init_test_repo_with_commit(repo, remote_ts, allow_filter);
            let repo_url = if allow_filter {
                path_to_file_url(repo)
            } else {
                repo.to_string_lossy().into_owned()
            };

            let fetched_sha =
                fetch_remote_head(&repo_url, Duration::from_secs(10), &cancel).unwrap();
            assert_eq!(fetched_sha, expected_sha);

            let fetched =
                fetch_remote_head_with_timestamp(&repo_url, Duration::from_secs(10), &cancel)
                    .unwrap();
            assert_eq!(
                fetched,
                RemoteHeadCommit {
                    commit: expected_sha.clone(),
                    commit_timestamp: remote_ts,
                }
            );
        }
    }

    #[test]
    fn check_for_update_now_with_compares_commit_dates_and_populates_cache() {
        let dir = tempdir().unwrap();
        let repo = dir.path().join("remote");
        fs::create_dir(&repo).unwrap();
        let remote_ts = 1_700_000_500;
        let remote_sha = init_test_repo_with_commit(&repo, remote_ts, true);
        let repo_url = path_to_file_url(&repo);
        let cache_path = dir.path().join("cache").join("update-check.json");
        let cancel = LfsCancelToken::new();

        let local_sha = "1111111111111111111111111111111111111111";

        // Newer local build must not be flagged as an update.
        let newer_local = BuildInfo {
            version: "0.9.0",
            commit: Some(local_sha),
            commit_timestamp: Some(remote_ts + 60),
            dirty: false,
        };
        let outcome = check_for_update_now_with(
            &repo_url,
            &newer_local,
            Some(&cache_path),
            Duration::from_secs(10),
            &cancel,
        )
        .unwrap();
        assert_eq!(
            outcome,
            UpdateCheckOutcome::LocalNewer {
                current_commit: local_sha.into(),
                remote_commit: remote_sha.clone(),
                current_dirty: false,
            }
        );
        let cached = load_cache_from_path(&cache_path).unwrap();
        assert_eq!(cached.remote_commit, remote_sha);
        assert_eq!(cached.remote_commit_timestamp, Some(remote_ts));

        // Older local build must be flagged as an update.
        let older_local = BuildInfo {
            version: "0.9.0",
            commit: Some(local_sha),
            commit_timestamp: Some(remote_ts - 60),
            dirty: true,
        };
        let outcome = check_for_update_now_with(
            &repo_url,
            &older_local,
            Some(&cache_path),
            Duration::from_secs(10),
            &cancel,
        )
        .unwrap();
        assert_eq!(
            outcome,
            UpdateCheckOutcome::UpdateAvailable {
                current_commit: local_sha.into(),
                remote_commit: remote_sha.clone(),
                current_dirty: true,
            }
        );

        // Exact commit match stays UpToDate and still populates the cached timestamp.
        let remote_sha_static: &'static str = Box::leak(remote_sha.clone().into_boxed_str());
        let exact_local = BuildInfo {
            version: "0.9.0",
            commit: Some(remote_sha_static),
            commit_timestamp: Some(remote_ts),
            dirty: false,
        };
        let outcome = check_for_update_now_with(
            &repo_url,
            &exact_local,
            Some(&cache_path),
            Duration::from_secs(10),
            &cancel,
        )
        .unwrap();
        assert_eq!(
            outcome,
            UpdateCheckOutcome::UpToDate {
                current_commit: remote_sha.clone(),
                remote_commit: remote_sha,
            }
        );
        let cached = load_cache_from_path(&cache_path).unwrap();
        assert_eq!(cached.remote_commit_timestamp, Some(remote_ts));
    }

    #[test]
    fn current_build_embeds_commit_timestamp_when_full_commit_is_known() {
        let info = build_info();
        if info.commit.is_some_and(|c| c.len() >= 40) {
            assert!(
                info.commit_timestamp.is_some_and(|ts| ts > 0),
                "expected build_info() to embed positive committer timestamp when built from Git"
            );
        }
    }

    #[test]
    fn cache_path_prefers_xdg_cache_home() {
        let p = update_check_cache_path_from(
            Some(OsStr::new("/tmp/xdg-cache")),
            Some(OsStr::new("/tmp/localappdata")),
            Some(OsStr::new("/tmp/home")),
        )
        .unwrap();
        assert_eq!(p, PathBuf::from("/tmp/xdg-cache/contra/update-check.json"));

        let fallback = update_check_cache_path_from(
            Some(OsStr::new("relative/ignored")),
            None,
            Some(OsStr::new("/tmp/home")),
        )
        .unwrap();
        assert_eq!(
            fallback,
            PathBuf::from("/tmp/home/.cache/contra/update-check.json")
        );
    }
}
