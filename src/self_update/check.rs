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
use ureq::config::RedirectAuthHeaders;
use ureq::tls::{RootCerts, TlsConfig};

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
const GITHUB_API_BODY_CAP: u64 = 256 * 1024;
const GITHUB_API_USER_AGENT: &str = concat!("contra/", env!("CARGO_PKG_VERSION"));
const GITHUB_API_VERSION: &str = "2022-11-28";
const MAX_ETAG_BYTES: usize = 256;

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
    #[serde(default)]
    pub etag: Option<String>,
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

#[cfg(unix)]
fn current_euid() -> u32 {
    extern "C" {
        fn geteuid() -> u32;
    }
    // SAFETY: `geteuid()` takes no arguments, cannot fail, and returns the
    // calling process's effective user ID.
    unsafe { geteuid() }
}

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
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            // Only remove private directories owned by the effective user so we
            // never touch directories created by other users in a shared temp dir.
            if meta.uid() != current_euid() || (meta.mode() & 0o077) != 0 {
                continue;
            }
        }
        let is_stale = meta
            .modified()
            .ok()
            .and_then(|m| now.duration_since(m).ok())
            .is_some_and(|age| age >= STALE_TEMP_DIR_AGE);
        if is_stale {
            let removed = fs::remove_dir_all(&path);
            #[cfg(windows)]
            if removed.is_err() {
                clear_readonly_recursive(&path);
                let _ = fs::remove_dir_all(&path);
            }
            #[cfg(not(windows))]
            let _ = removed;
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

#[cfg(windows)]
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
        let removed = fs::remove_dir_all(&self.path);
        #[cfg(windows)]
        if removed.is_err() {
            // Git writes loose objects and packfiles read-only, which prevents
            // `remove_dir_all` from deleting them on Windows until cleared.
            clear_readonly_recursive(&self.path);
            let _ = fs::remove_dir_all(&self.path);
        }
        #[cfg(not(windows))]
        let _ = removed;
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GitConfigMode {
    Normal,
    Isolated,
}

#[derive(Clone, Copy)]
struct GitRunOptions {
    timeout: Duration,
    reported_timeout: Duration,
    config_mode: GitConfigMode,
}

#[derive(Clone, Copy)]
struct GitDeadline {
    deadline: Instant,
    reported_timeout: Duration,
    config_mode: GitConfigMode,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct GitCheckError {
    message: String,
    not_found: bool,
}

impl GitCheckError {
    fn other(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            not_found: false,
        }
    }
}

#[cfg(test)]
thread_local! {
    static TEST_GIT_BASE_ENV: std::cell::RefCell<Vec<(String, String)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

fn run_git_with_timeout(
    cwd: &Path,
    args: &[&str],
    opts: GitRunOptions,
    cancel: &LfsCancelToken,
    action: &str,
    timeout_target: Option<&str>,
) -> Result<GitCommandOutput, GitCheckError> {
    if cancel.is_cancelled() {
        return Err(GitCheckError::other("Update check cancelled."));
    }

    let mut cmd = Command::new("git");
    #[cfg(test)]
    TEST_GIT_BASE_ENV.with(|cell| {
        for (key, value) in cell.borrow().iter() {
            cmd.env(key, value);
        }
    });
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
        ]);
    match opts.config_mode {
        GitConfigMode::Normal => {
            cmd.args(["-c", "protocol.ssh.allow=always"]);
        }
        GitConfigMode::Isolated => {
            #[cfg(windows)]
            let null_config = "NUL";
            #[cfg(not(windows))]
            let null_config = "/dev/null";
            cmd.env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", null_config)
                .env_remove("GIT_CONFIG")
                .env_remove("GIT_CONFIG_COUNT")
                .env_remove("GIT_CONFIG_PARAMETERS")
                .args(["-c", "protocol.ssh.allow=never"]);
        }
    }
    #[cfg(test)]
    cmd.args(["-c", "protocol.file.allow=always"]);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_isolated_process_group(&mut cmd);

    let mut child = cmd.spawn().map_err(|err| {
        let not_found = err.kind() == io::ErrorKind::NotFound && cwd.is_dir();
        let message = if not_found {
            "Failed to run `git` (not found in PATH).".into()
        } else {
            format!("Failed to run `{action}`: {err}")
        };
        GitCheckError { message, not_found }
    })?;

    if !cancel.register_pid(child.id()) {
        cancel.terminate_and_clear(&mut child);
        return Err(GitCheckError::other("Update check cancelled."));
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
            return Err(GitCheckError::other("Update check cancelled."));
        }
        match cancel.try_wait_and_clear(&mut child) {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if started.elapsed() >= opts.timeout {
                    cancel.terminate_and_clear(&mut child);
                    return Err(GitCheckError::other(format_timeout_error(
                        opts.reported_timeout,
                        timeout_target,
                        action,
                    )));
                }
                thread::sleep(POLL_INTERVAL);
            }
            Err(err) => {
                cancel.terminate_and_clear(&mut child);
                return Err(GitCheckError::other(format!(
                    "Failed while waiting for `{action}`: {err}"
                )));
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
    opts: GitRunOptions,
    cancel: &LfsCancelToken,
) -> Result<String, GitCheckError> {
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
        opts,
        cancel,
        "git ls-remote",
        Some(repo_url),
    )?;

    if !output.status.success() {
        return Err(GitCheckError::other(format_git_failure(
            "git ls-remote",
            output.status,
            &output.stderr,
        )));
    }

    let stdout_text = String::from_utf8_lossy(&output.stdout);
    parse_ls_remote_head(&stdout_text).map_err(GitCheckError::other)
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
    fetch_remote_head_in_dir(
        scratch.path(),
        repo_url,
        GitRunOptions {
            timeout,
            reported_timeout: timeout,
            config_mode: GitConfigMode::Normal,
        },
        cancel,
    )
    .map_err(|err| err.message)
}

fn is_filter_unsupported_error(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("filter") || lower.contains("unknown option")
}

fn init_bare_repo_in(
    repo: &TempBareRepo,
    repo_url: &str,
    budget: GitDeadline,
    cancel: &LfsCancelToken,
) -> Result<(), GitCheckError> {
    if cancel.is_cancelled() {
        return Err(GitCheckError::other("Update check cancelled."));
    }
    let remaining = remaining_timeout(
        budget.deadline,
        budget.reported_timeout,
        Some(repo_url),
        "git init",
    )
    .map_err(GitCheckError::other)?;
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
        GitRunOptions {
            timeout: remaining,
            reported_timeout: budget.reported_timeout,
            config_mode: budget.config_mode,
        },
        cancel,
        "git init",
        Some(repo_url),
    )?;
    if !init_out.status.success() {
        return Err(GitCheckError::other(format_git_failure(
            "git init",
            init_out.status,
            &init_out.stderr,
        )));
    }
    Ok(())
}

fn init_temp_bare_repo(
    repo_url: &str,
    budget: GitDeadline,
    cancel: &LfsCancelToken,
) -> Result<TempBareRepo, GitCheckError> {
    let repo = TempBareRepo::create().map_err(GitCheckError::other)?;
    init_bare_repo_in(&repo, repo_url, budget, cancel)?;
    Ok(repo)
}

fn fetch_head_into_bare_repo(
    repo: &TempBareRepo,
    repo_url: &str,
    filter: Option<&str>,
    budget: GitDeadline,
    cancel: &LfsCancelToken,
) -> Result<GitCommandOutput, GitCheckError> {
    let remaining = remaining_timeout(
        budget.deadline,
        budget.reported_timeout,
        Some(repo_url),
        "git fetch",
    )
    .map_err(GitCheckError::other)?;
    // Pass `--git-dir=.` explicitly so bare-repository operations succeed when
    // the user has configured `safe.bareRepository = explicit`.
    let mut args = vec![
        "--git-dir=.",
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
        GitRunOptions {
            timeout: remaining,
            reported_timeout: budget.reported_timeout,
            config_mode: budget.config_mode,
        },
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
        GitDeadline {
            deadline: Instant::now() + timeout,
            reported_timeout: timeout,
            config_mode: GitConfigMode::Normal,
        },
        cancel,
    )
    .map_err(|err| err.message)
}

fn fetch_remote_head_with_timestamp_until(
    mut repo: TempBareRepo,
    repo_url: &str,
    budget: GitDeadline,
    cancel: &LfsCancelToken,
) -> Result<RemoteHeadCommit, GitCheckError> {
    init_bare_repo_in(&repo, repo_url, budget, cancel)?;
    let filter_attempts = [Some("--filter=tree:0"), Some("--filter=blob:none"), None];
    let mut last_err: Option<GitCheckError> = None;
    for (idx, filter) in filter_attempts.iter().enumerate() {
        if idx > 0 {
            repo = init_temp_bare_repo(repo_url, budget, cancel)?;
        }
        let fetch_out = fetch_head_into_bare_repo(&repo, repo_url, *filter, budget, cancel)?;
        if fetch_out.status.success() {
            last_err = None;
            break;
        }
        let stderr_text = String::from_utf8_lossy(&fetch_out.stderr);
        let can_retry =
            filter.is_some() && is_filter_unsupported_error(&stderr_text) && !cancel.is_cancelled();
        if !can_retry {
            return Err(GitCheckError::other(format_git_failure(
                "git fetch",
                fetch_out.status,
                &fetch_out.stderr,
            )));
        }
        last_err = Some(GitCheckError::other(format_git_failure(
            "git fetch",
            fetch_out.status,
            &fetch_out.stderr,
        )));
    }
    if let Some(err) = last_err {
        return Err(err);
    }

    let remaining = remaining_timeout(
        budget.deadline,
        budget.reported_timeout,
        Some(repo_url),
        "git log",
    )
    .map_err(GitCheckError::other)?;
    let log_out = run_git_with_timeout(
        repo.path(),
        &[
            "--git-dir=.",
            "-c",
            "promisor.quiet=true",
            "log",
            "-1",
            "--no-patch",
            "--no-show-signature",
            "--format=%H%n%ct",
            "FETCH_HEAD",
        ],
        GitRunOptions {
            timeout: remaining,
            reported_timeout: budget.reported_timeout,
            config_mode: budget.config_mode,
        },
        cancel,
        "git log",
        Some(repo_url),
    )?;
    if !log_out.status.success() {
        return Err(GitCheckError::other(format_git_failure(
            "git log",
            log_out.status,
            &log_out.stderr,
        )));
    }

    let stdout_text = String::from_utf8_lossy(&log_out.stdout);
    parse_commit_and_timestamp(&stdout_text).map_err(GitCheckError::other)
}

fn is_valid_github_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment.len() <= 100
        && segment != "."
        && segment != ".."
        && segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn github_commits_api_url(repo_url: &str) -> Option<String> {
    let rest = repo_url.strip_prefix("https://github.com/")?;
    if rest.contains(['?', '#', '\\']) {
        return None;
    }
    let trimmed = rest.strip_suffix('/').unwrap_or(rest);
    let mut segments = trimmed.split('/');
    let owner = segments.next()?;
    let raw_repo = segments.next()?;
    if segments.next().is_some() {
        return None;
    }
    let repo = raw_repo.strip_suffix(".git").unwrap_or(raw_repo);
    if !is_valid_github_segment(owner) || !is_valid_github_segment(repo) {
        return None;
    }
    // Use the list endpoint with `per_page=1` rather than `/commits/HEAD`: the
    // single-commit endpoint embeds `files` and unified `patch` diffs, which can
    // exceed `GITHUB_API_BODY_CAP` on large commits, while the list endpoint
    // defaults to the default branch, omits diffs, and still supports `ETag`.
    Some(format!(
        "https://api.github.com/repos/{owner}/{repo}/commits?per_page=1"
    ))
}

fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m = i64::from(month);
    let d = i64::from(day);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => 0,
    }
}

fn parse_ascii_digits(s: &str) -> Option<u32> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<u32>().ok()
}

fn parse_rfc3339_unix_timestamp(input: &str) -> Option<i64> {
    let bytes = input.as_bytes();
    if bytes.len() < 20 || !input.is_ascii() {
        return None;
    }
    if bytes[4] != b'-'
        || bytes[7] != b'-'
        || !matches!(bytes[10], b'T' | b't')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let year = i64::from(parse_ascii_digits(&input[0..4])?);
    let month = parse_ascii_digits(&input[5..7])?;
    let day = parse_ascii_digits(&input[8..10])?;
    let hour = parse_ascii_digits(&input[11..13])?;
    let minute = parse_ascii_digits(&input[14..16])?;
    let second = parse_ascii_digits(&input[17..19])?;

    if !(1..=12).contains(&month)
        || !(1..=days_in_month(year, month)).contains(&day)
        || hour > 23
        || minute > 59
        || second > 59
    {
        return None;
    }

    let rest = &input[19..];
    let tz = if let Some(after_dot) = rest.strip_prefix('.') {
        let frac_len = after_dot.bytes().take_while(|b| b.is_ascii_digit()).count();
        if frac_len == 0 {
            return None;
        }
        &after_dot[frac_len..]
    } else {
        rest
    };

    let offset_secs: i64 = if tz == "Z" || tz == "z" {
        0
    } else {
        let tb = tz.as_bytes();
        if tb.len() != 6 || tb[3] != b':' {
            return None;
        }
        let sign: i64 = match tb[0] {
            b'+' => 1,
            b'-' => -1,
            _ => return None,
        };
        let off_h = parse_ascii_digits(&tz[1..3])?;
        let off_m = parse_ascii_digits(&tz[4..6])?;
        if off_h > 23 || off_m > 59 {
            return None;
        }
        sign * (i64::from(off_h) * 3600 + i64::from(off_m) * 60)
    };

    let days = days_from_civil(year, month, day);
    let time_of_day = i64::from(hour) * 3600 + i64::from(minute) * 60 + i64::from(second);
    days.checked_mul(86_400)?
        .checked_add(time_of_day)?
        .checked_sub(offset_secs)
}

fn sanitize_etag(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > MAX_ETAG_BYTES
        || !trimmed.bytes().all(|b| (0x21..=0x7e).contains(&b))
    {
        return None;
    }
    Some(trimmed.to_owned())
}

#[derive(Debug, PartialEq, Eq)]
struct ResolvedRemoteHead {
    commit: String,
    commit_timestamp: Option<i64>,
    etag: Option<String>,
}

struct CachedGitHubHead {
    commit: String,
    commit_timestamp: Option<i64>,
    etag: String,
}

#[derive(Deserialize)]
struct GitHubCommitResponse {
    sha: String,
    commit: Option<GitHubCommitDetails>,
}

#[derive(Deserialize)]
struct GitHubCommitDetails {
    committer: Option<GitHubCommitter>,
}

#[derive(Deserialize)]
struct GitHubCommitter {
    date: Option<String>,
}

fn perform_github_head_request(
    endpoint_url: &str,
    may_need_stage2: bool,
    conditional: Option<CachedGitHubHead>,
    timeout: Duration,
    https_only: bool,
) -> Result<ResolvedRemoteHead, String> {
    let config_builder = ureq::Agent::config_builder()
        .timeout_global(Some(timeout))
        .http_status_as_error(false)
        .https_only(https_only)
        .max_redirects(5)
        .redirect_auth_headers(RedirectAuthHeaders::Never)
        .user_agent(GITHUB_API_USER_AGENT)
        .tls_config(
            TlsConfig::builder()
                .root_certs(RootCerts::PlatformVerifier)
                .build(),
        );
    #[cfg(test)]
    let config_builder = if !https_only {
        // Bypass environment proxy settings when hitting a local loopback test server.
        config_builder.proxy(None)
    } else {
        config_builder
    };
    let agent = config_builder.build().new_agent();

    let mut req = agent
        .get(endpoint_url)
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", GITHUB_API_VERSION);
    if let Some(cached) = conditional.as_ref() {
        req = req.header("If-None-Match", cached.etag.as_str());
    }

    let mut response = req
        .call()
        .map_err(|err| format!("GitHub API request failed: {err}"))?;
    let status = response.status().as_u16();
    let etag_header = response
        .headers()
        .get("etag")
        .and_then(|v| v.to_str().ok())
        .and_then(sanitize_etag);
    let ratelimit_remaining = response
        .headers()
        .get("x-ratelimit-remaining")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let retry_after = response
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty());

    match status {
        200 => {
            let body = response
                .body_mut()
                .with_config()
                .limit(GITHUB_API_BODY_CAP)
                .read_to_vec()
                .map_err(|err| format!("Failed to read GitHub API response: {err}"))?;
            let commits: Vec<GitHubCommitResponse> = serde_json::from_slice(&body)
                .map_err(|err| format!("Failed to parse GitHub API response JSON: {err}"))?;
            let Some(parsed) = commits.into_iter().next() else {
                return Err("GitHub API returned no commits for the default branch.".into());
            };
            let Some(commit) = normalize_hex_commit(&parsed.sha, 40, 64) else {
                return Err("GitHub API returned an invalid HEAD commit hash.".into());
            };
            let commit_timestamp = match parsed
                .commit
                .and_then(|c| c.committer)
                .and_then(|c| c.date)
            {
                Some(date) => match parse_rfc3339_unix_timestamp(&date) {
                    Some(ts) => Some(ts),
                    None => {
                        return Err(format!(
                            "GitHub API returned an invalid committer timestamp: {date}"
                        ));
                    }
                },
                None if may_need_stage2 => {
                    return Err(
                        "GitHub API response did not include a committer timestamp.".into(),
                    );
                }
                None => None,
            };
            Ok(ResolvedRemoteHead {
                commit,
                commit_timestamp,
                etag: etag_header,
            })
        }
        304 => {
            let Some(cached) = conditional else {
                return Err(
                    "GitHub API returned unexpected HTTP 304 without a cached ETag.".into(),
                );
            };
            Ok(ResolvedRemoteHead {
                commit: cached.commit,
                commit_timestamp: cached.commit_timestamp,
                etag: Some(etag_header.unwrap_or(cached.etag)),
            })
        }
        403 | 429 => {
            let remaining_zero = ratelimit_remaining
                .as_deref()
                .is_some_and(|v| v.trim() == "0");
            if status == 429 || remaining_zero || retry_after.is_some() {
                if let Some(wait) = retry_after {
                    Err(format!(
                        "GitHub API rate limit exceeded (HTTP {status}; retry after {wait})."
                    ))
                } else {
                    Err(format!("GitHub API rate limit exceeded (HTTP {status})."))
                }
            } else {
                Err(format!("GitHub API returned HTTP {status}."))
            }
        }
        other => Err(format!("GitHub API returned HTTP {other}.")),
    }
}

fn fetch_github_head_from_endpoint(
    endpoint_url: &str,
    may_need_stage2: bool,
    previous_cache: Option<&UpdateCheckCache>,
    deadline: Instant,
    reported_timeout: Duration,
    cancel: &LfsCancelToken,
    https_only: bool,
) -> Result<ResolvedRemoteHead, String> {
    if cancel.is_cancelled() {
        return Err("Update check cancelled.".into());
    }
    let initial_remaining = remaining_timeout(
        deadline,
        reported_timeout,
        Some(endpoint_url),
        "GitHub API request",
    )?;
    let conditional = previous_cache.and_then(|cache| {
        let etag = cache.etag.as_deref().and_then(sanitize_etag)?;
        let commit = normalize_hex_commit(&cache.remote_commit, 40, 64)?;
        if may_need_stage2 && cache.remote_commit_timestamp.is_none() {
            return None;
        }
        Some(CachedGitHubHead {
            commit,
            commit_timestamp: cache.remote_commit_timestamp,
            etag,
        })
    });

    let url = endpoint_url.to_owned();
    let (tx, rx) = mpsc::channel();
    thread::Builder::new()
        .name("contra-update-http".into())
        .spawn(move || {
            let result = perform_github_head_request(
                &url,
                may_need_stage2,
                conditional,
                initial_remaining,
                https_only,
            );
            let _ = tx.send(result);
        })
        .map_err(|err| format!("Failed to spawn GitHub API request thread: {err}"))?;

    loop {
        if cancel.is_cancelled() {
            return Err("Update check cancelled.".into());
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(format_timeout_error(
                reported_timeout,
                Some(endpoint_url),
                "GitHub API request",
            ));
        }
        match rx.recv_timeout(remaining.min(POLL_INTERVAL)) {
            Ok(result) => return result,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err("GitHub API request thread terminated unexpectedly.".into());
            }
        }
    }
}

fn fetch_remote_via_git(
    repo_url: &str,
    info: &BuildInfo,
    may_need_stage2: bool,
    budget: GitDeadline,
    cancel: &LfsCancelToken,
) -> Result<(String, Option<i64>), GitCheckError> {
    let scratch = TempBareRepo::create().map_err(GitCheckError::other)?;
    let remaining = remaining_timeout(
        budget.deadline,
        budget.reported_timeout,
        Some(repo_url),
        "git ls-remote",
    )
    .map_err(GitCheckError::other)?;
    // Reserve half of this attempt's budget for stage 2 (`git fetch`) when a
    // commit timestamp comparison may be needed, so a slow `ls-remote` cannot starve it.
    let stage1_timeout = if may_need_stage2 {
        (remaining / 2).max(Duration::from_secs(1)).min(remaining)
    } else {
        remaining
    };
    let ls_remote_commit = fetch_remote_head_in_dir(
        scratch.path(),
        repo_url,
        GitRunOptions {
            timeout: stage1_timeout,
            reported_timeout: stage1_timeout,
            config_mode: budget.config_mode,
        },
        cancel,
    )?;

    let current_lower = info.commit.map(|c| c.to_ascii_lowercase());
    let matched_exact = current_lower
        .as_deref()
        .is_some_and(|cur| cur == ls_remote_commit);
    let matched = current_lower
        .as_deref()
        .is_some_and(|cur| commits_match(cur, &ls_remote_commit));

    if matched {
        // When the remote HEAD matches the running commit exactly, reuse the
        // local build's committer timestamp without a second network round trip.
        let ts = if matched_exact {
            info.commit_timestamp
        } else {
            None
        };
        Ok((ls_remote_commit, ts))
    } else if may_need_stage2 {
        // Only fetch the remote HEAD commit object when hashes differ and the
        // running build has a commit timestamp to compare against.
        let fetched =
            fetch_remote_head_with_timestamp_until(scratch, repo_url, budget, cancel)?;
        Ok((fetched.commit, Some(fetched.commit_timestamp)))
    } else {
        Ok((ls_remote_commit, None))
    }
}

fn resolve_remote_head(
    repo_url: &str,
    info: &BuildInfo,
    previous_cache: Option<&UpdateCheckCache>,
    timeout: Duration,
    cancel: &LfsCancelToken,
) -> Result<ResolvedRemoteHead, String> {
    let now = Instant::now();
    let deadline = now + timeout;
    let may_need_stage2 = info.commit.is_some() && info.commit_timestamp.is_some();
    let api_url = github_commits_api_url(repo_url);
    let has_https_fallback = api_url.is_some();

    // Reserve headroom for the isolated-config retry (and the GitHub HTTPS
    // fallback when applicable) so a stalled first `git` attempt cannot
    // exhaust the entire deadline, while still honoring proxies and custom CA
    // certs on the initial attempt.
    let normal_share = if has_https_fallback {
        (timeout / 5) * 3
    } else {
        (timeout / 3) * 2
    };
    let normal_budget = normal_share.max(Duration::from_secs(1)).min(timeout);
    let normal_deadline = (now + normal_budget).min(deadline);

    let mut git_err = match fetch_remote_via_git(
        repo_url,
        info,
        may_need_stage2,
        GitDeadline {
            deadline: normal_deadline,
            reported_timeout: normal_budget,
            config_mode: GitConfigMode::Normal,
        },
        cancel,
    ) {
        Ok((commit, commit_timestamp)) => {
            return Ok(ResolvedRemoteHead {
                commit,
                commit_timestamp,
                etag: None,
            });
        }
        Err(err) => err,
    };

    if cancel.is_cancelled() {
        return Err("Update check cancelled.".into());
    }

    // Retry once without system/global Git config and with SSH disabled so
    // rules such as `url.*.insteadOf` cannot hijack public HTTPS checks.
    if !git_err.not_found {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if !remaining.is_zero() {
            let isolated_budget = if has_https_fallback {
                (remaining / 2)
                    .max(Duration::from_millis(1))
                    .min(remaining)
            } else {
                remaining
            };
            let isolated_deadline = (Instant::now() + isolated_budget).min(deadline);
            match fetch_remote_via_git(
                repo_url,
                info,
                may_need_stage2,
                GitDeadline {
                    deadline: isolated_deadline,
                    reported_timeout: isolated_budget,
                    config_mode: GitConfigMode::Isolated,
                },
                cancel,
            ) {
                Ok((commit, commit_timestamp)) => {
                    return Ok(ResolvedRemoteHead {
                        commit,
                        commit_timestamp,
                        etag: None,
                    });
                }
                Err(err) => {
                    if cancel.is_cancelled() {
                        return Err("Update check cancelled.".into());
                    }
                    if err.message != git_err.message {
                        git_err.message = format!(
                            "{} Retry without Git config failed: {}",
                            git_err.message, err.message
                        );
                    }
                }
            }
        }
    }

    if let Some(endpoint_url) = api_url {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if !remaining.is_zero() && !cancel.is_cancelled() {
            match fetch_github_head_from_endpoint(
                &endpoint_url,
                may_need_stage2,
                previous_cache,
                deadline,
                timeout,
                cancel,
                true,
            ) {
                Ok(resolved) => return Ok(resolved),
                Err(https_err) => {
                    if cancel.is_cancelled() {
                        return Err("Update check cancelled.".into());
                    }
                    return Err(format!(
                        "{} HTTPS fallback also failed: {https_err}",
                        git_err.message
                    ));
                }
            }
        }
    }

    if cancel.is_cancelled() {
        Err("Update check cancelled.".into())
    } else {
        Err(git_err.message)
    }
}

fn check_for_update_now_with(
    repo_url: &str,
    info: &BuildInfo,
    cache_path: Option<&Path>,
    timeout: Duration,
    cancel: &LfsCancelToken,
) -> Result<UpdateCheckOutcome, String> {
    // Load any existing cache entry (even if its TTL expired) before checking
    // so the GitHub HTTPS fallback can issue a conditional `If-None-Match` GET.
    let previous_cache = cache_path.and_then(load_cache_from_path);
    let resolved =
        match resolve_remote_head(repo_url, info, previous_cache.as_ref(), timeout, cancel) {
            Ok(resolved) => resolved,
            Err(err) => {
                if !cancel.is_cancelled() {
                    if let Some(path) = cache_path {
                        record_failure_backoff(path, now_unix_secs());
                    }
                }
                return Err(err);
            }
        };

    if let Some(path) = cache_path {
        clear_failure_backoff(path);
        let cache = UpdateCheckCache {
            checked_at_unix: now_unix_secs(),
            remote_commit: resolved.commit.clone(),
            remote_commit_timestamp: resolved.commit_timestamp,
            etag: resolved.etag,
        };
        let _ = save_cache_to_path(path, &cache);
    }
    Ok(evaluate_commit_match(
        info,
        &resolved.commit,
        resolved.commit_timestamp,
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
            etag: Some("W/\"etag-1\"".into()),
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
        assert_eq!(legacy.etag, None);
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

    fn with_test_git_base_env<T>(vars: &[(&str, &str)], f: impl FnOnce() -> T) -> T {
        struct Reset(Vec<(String, String)>);
        impl Drop for Reset {
            fn drop(&mut self) {
                TEST_GIT_BASE_ENV.with(|cell| *cell.borrow_mut() = std::mem::take(&mut self.0));
            }
        }
        let prev = TEST_GIT_BASE_ENV.with(|cell| {
            let mut guard = cell.borrow_mut();
            let next = vars
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect();
            std::mem::replace(&mut *guard, next)
        });
        let _reset = Reset(prev);
        f()
    }

    #[test]
    fn github_commits_api_url_parses_valid_and_rejects_invalid_urls() {
        assert_eq!(
            github_commits_api_url("https://github.com/omakoto/contra").as_deref(),
            Some("https://api.github.com/repos/omakoto/contra/commits?per_page=1")
        );
        assert_eq!(
            github_commits_api_url("https://github.com/omakoto/contra.git").as_deref(),
            Some("https://api.github.com/repos/omakoto/contra/commits?per_page=1")
        );
        assert_eq!(
            github_commits_api_url("https://github.com/omakoto/contra/").as_deref(),
            Some("https://api.github.com/repos/omakoto/contra/commits?per_page=1")
        );
        assert_eq!(
            github_commits_api_url("https://github.com/omakoto/my_repo-1.rs.git/").as_deref(),
            Some("https://api.github.com/repos/omakoto/my_repo-1.rs/commits?per_page=1")
        );

        for bad in [
            "http://github.com/omakoto/contra",
            "https://gitlab.com/omakoto/contra",
            "https://github.com.evil.com/omakoto/contra",
            "https://github.com/omakoto",
            "https://github.com/omakoto/",
            "https://github.com//contra",
            "https://github.com/omakoto/contra//",
            "https://github.com/omakoto/contra/extra",
            "https://github.com/./contra",
            "https://github.com/../contra",
            "https://github.com/omakoto/..",
            "https://github.com/omakoto/.git",
            "https://github.com/omakoto/..git",
            "https://github.com/omakoto/...git",
            "https://github.com/omakoto/contra?tab=readme",
            "https://github.com/omakoto/contra#section",
            "https://github.com/omakoto/%2e%2e",
            "https://github.com/user@evil/contra",
            "https://github.com/omakoto/contra\\foo",
        ] {
            assert_eq!(github_commits_api_url(bad), None, "expected None for {bad}");
        }
    }

    #[test]
    fn parse_rfc3339_unix_timestamp_handles_utc_offsets_fractions_and_invalid() {
        assert_eq!(parse_rfc3339_unix_timestamp("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            parse_rfc3339_unix_timestamp("2000-02-29T00:00:00Z"),
            Some(951_782_400)
        );
        assert_eq!(
            parse_rfc3339_unix_timestamp("2023-11-14T22:13:20Z"),
            Some(1_700_000_000)
        );
        assert_eq!(
            parse_rfc3339_unix_timestamp("2024-02-29T12:34:56Z"),
            Some(1_709_210_096)
        );
        assert_eq!(
            parse_rfc3339_unix_timestamp("2024-02-29t21:34:56.789+09:00"),
            Some(1_709_210_096)
        );
        assert_eq!(
            parse_rfc3339_unix_timestamp("2024-02-29T07:04:56.1-05:30"),
            Some(1_709_210_096)
        );

        for bad in [
            "",
            "2024-02-29",
            "2024-02-29 12:34:56Z",
            "2024-02-29T12:34:56",
            "2024-02-29T12:34:56.Z",
            "2023-02-29T00:00:00Z",
            "1900-02-29T00:00:00Z",
            "2024-13-01T00:00:00Z",
            "2024-01-00T00:00:00Z",
            "2024-01-01T24:00:00Z",
            "2024-01-01T00:60:00Z",
            "2024-01-01T00:00:60Z",
            "2024-01-01T00:00:00+24:00",
            "2024-01-01T00:00:00+00:60",
            "2024-01-01T00:00:00+0000",
            "2024-01-01T00:00:00Zextra",
        ] {
            assert_eq!(
                parse_rfc3339_unix_timestamp(bad),
                None,
                "expected None for {bad}"
            );
        }
    }

    #[test]
    fn fetch_remote_head_with_timestamp_supports_safe_bare_repository_explicit() {
        let dir = tempdir().unwrap();
        let repo = dir.path().join("remote");
        fs::create_dir(&repo).unwrap();
        let remote_ts = 1_700_000_500;
        let expected_sha = init_test_repo_with_commit(&repo, remote_ts, true);
        let repo_url = path_to_file_url(&repo);
        let cfg_path = dir.path().join("explicit-bare.gitconfig");
        fs::write(&cfg_path, "[safe]\n\tbareRepository = explicit\n").unwrap();
        let cfg_str = cfg_path.to_string_lossy().into_owned();
        let cancel = LfsCancelToken::new();

        // Exercise normal mode directly (without isolated-config retry) so
        // `--git-dir=.` is required for `git fetch` and `git log` to pass.
        let fetched = with_test_git_base_env(
            &[("GIT_CONFIG_GLOBAL", &cfg_str), ("GIT_CONFIG_NOSYSTEM", "1")],
            || fetch_remote_head_with_timestamp(&repo_url, Duration::from_secs(10), &cancel),
        )
        .unwrap();
        assert_eq!(
            fetched,
            RemoteHeadCommit {
                commit: expected_sha,
                commit_timestamp: remote_ts,
            }
        );
    }

    #[test]
    fn check_for_update_now_with_retries_with_isolated_git_config_on_instead_of_failure() {
        let dir = tempdir().unwrap();
        let repo = dir.path().join("remote");
        fs::create_dir(&repo).unwrap();
        let remote_ts = 1_700_000_500;
        let remote_sha = init_test_repo_with_commit(&repo, remote_ts, true);
        let repo_url = path_to_file_url(&repo);
        let bad_cfg = dir.path().join("bad.gitconfig");
        fs::write(
            &bad_cfg,
            "[url \"git://127.0.0.1/blocked/\"]\n\tinsteadOf = file://\n",
        )
        .unwrap();
        let bad_cfg_str = bad_cfg.to_string_lossy().into_owned();
        let cache_path = dir.path().join("cache").join("update-check.json");
        let cancel = LfsCancelToken::new();
        let info = BuildInfo {
            version: "0.9.0",
            commit: Some("1111111111111111111111111111111111111111"),
            commit_timestamp: Some(remote_ts - 60),
            dirty: false,
        };

        with_test_git_base_env(
            &[
                ("GIT_CONFIG_GLOBAL", &bad_cfg_str),
                ("GIT_CONFIG_NOSYSTEM", "1"),
            ],
            || {
                assert!(fetch_remote_head(&repo_url, Duration::from_secs(10), &cancel).is_err());
                let outcome = check_for_update_now_with(
                    &repo_url,
                    &info,
                    Some(&cache_path),
                    Duration::from_secs(10),
                    &cancel,
                )
                .unwrap();
                assert_eq!(
                    outcome,
                    UpdateCheckOutcome::UpdateAvailable {
                        current_commit: "1111111111111111111111111111111111111111".into(),
                        remote_commit: remote_sha.clone(),
                        current_dirty: false,
                    }
                );
            },
        );
        let cached = load_cache_from_path(&cache_path).unwrap();
        assert_eq!(cached.etag, None);
        assert_eq!(cached.remote_commit_timestamp, Some(remote_ts));
    }

    fn spawn_mock_http_server(raw_response: String) -> (String, thread::JoinHandle<String>) {
        use std::io::Write as _;
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let mut req_buf = Vec::new();
            let mut chunk = [0u8; 1024];
            while req_buf.len() < 16 * 1024 {
                match stream.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => {
                        req_buf.extend_from_slice(&chunk[..n]);
                        if req_buf.windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                    }
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            let _ = stream.write_all(raw_response.as_bytes());
            let _ = stream.flush();
            String::from_utf8_lossy(&req_buf).into_owned()
        });
        (
            format!("http://{addr}/repos/omakoto/contra/commits?per_page=1"),
            handle,
        )
    }

    #[test]
    fn github_http_fallback_handles_ok_not_modified_rate_limit_and_malformed_json() {
        let sha = "ff3a86d1234567890abcdef1234567890abcdef1";
        let cancel = LfsCancelToken::new();
        let timeout = Duration::from_secs(5);

        // 200 OK with ETag and required GitHub API headers; omit If-None-Match
        // when stage 2 needs a timestamp that the cached entry lacks.
        let body = format!(
            r#"[{{"sha":"{}","commit":{{"committer":{{"date":"2024-02-29T12:34:56Z"}}}}}}]"#,
            sha.to_ascii_uppercase()
        );
        let ok_resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nETag:  \"v1\" \r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let (ok_url, ok_srv) = spawn_mock_http_server(ok_resp);
        let stale_without_ts = UpdateCheckCache {
            checked_at_unix: 100,
            remote_commit: sha.into(),
            remote_commit_timestamp: None,
            etag: Some("\"old\"".into()),
        };
        let ok_res = fetch_github_head_from_endpoint(
            &ok_url,
            true,
            Some(&stale_without_ts),
            Instant::now() + timeout,
            timeout,
            &cancel,
            false,
        )
        .unwrap();
        let ok_req = ok_srv.join().unwrap().to_ascii_lowercase();
        assert!(ok_req.contains("accept: application/vnd.github+json"));
        assert!(ok_req.contains(&format!("user-agent: {}", GITHUB_API_USER_AGENT.to_ascii_lowercase())));
        assert!(ok_req.contains("x-github-api-version: 2022-11-28"));
        assert!(!ok_req.contains("if-none-match:"));
        assert_eq!(
            ok_res,
            ResolvedRemoteHead {
                commit: sha.into(),
                commit_timestamp: Some(1_709_210_096),
                etag: Some("\"v1\"".into()),
            }
        );

        // 304 Not Modified reuses the cached commit/timestamp and ETag.
        let (nm_url, nm_srv) = spawn_mock_http_server(
            "HTTP/1.1 304 Not Modified\r\nConnection: close\r\n\r\n".into(),
        );
        let cached = UpdateCheckCache {
            checked_at_unix: 100,
            remote_commit: sha.into(),
            remote_commit_timestamp: Some(1_709_210_096),
            etag: Some("\"v1\"".into()),
        };
        let nm_res = fetch_github_head_from_endpoint(
            &nm_url,
            true,
            Some(&cached),
            Instant::now() + timeout,
            timeout,
            &cancel,
            false,
        )
        .unwrap();
        let nm_req = nm_srv.join().unwrap();
        assert!(nm_req.to_ascii_lowercase().contains("if-none-match: \"v1\""));
        assert_eq!(
            nm_res,
            ResolvedRemoteHead {
                commit: sha.into(),
                commit_timestamp: Some(1_709_210_096),
                etag: Some("\"v1\"".into()),
            }
        );

        // 403 rate limit reports a rate-limit error.
        let (rl_url, rl_srv) = spawn_mock_http_server(
            "HTTP/1.1 403 Forbidden\r\nX-RateLimit-Remaining: 0\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .into(),
        );
        let rl_err = fetch_github_head_from_endpoint(
            &rl_url,
            false,
            None,
            Instant::now() + timeout,
            timeout,
            &cancel,
            false,
        )
        .unwrap_err();
        let _ = rl_srv.join().unwrap();
        assert!(
            rl_err.to_ascii_lowercase().contains("rate limit"),
            "unexpected error: {rl_err}"
        );

        // Malformed JSON on 200 OK returns an error.
        let (bad_url, bad_srv) = spawn_mock_http_server(
            "HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\n{bad".into(),
        );
        assert!(fetch_github_head_from_endpoint(
            &bad_url,
            false,
            None,
            Instant::now() + timeout,
            timeout,
            &cancel,
            false,
        )
        .is_err());
        let _ = bad_srv.join().unwrap();

        // Empty JSON array on 200 OK returns a clear error.
        let (empty_url, empty_srv) = spawn_mock_http_server(
            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n[]".into(),
        );
        let empty_err = fetch_github_head_from_endpoint(
            &empty_url,
            false,
            None,
            Instant::now() + timeout,
            timeout,
            &cancel,
            false,
        )
        .unwrap_err();
        let _ = empty_srv.join().unwrap();
        assert!(empty_err.contains("no commits"), "unexpected error: {empty_err}");

        // HTTPS-only mode rejects plaintext HTTP URLs without connecting.
        assert!(fetch_github_head_from_endpoint(
            "http://127.0.0.1:1/repos/omakoto/contra/commits?per_page=1",
            false,
            None,
            Instant::now() + timeout,
            timeout,
            &cancel,
            true,
        )
        .is_err());
    }
}
