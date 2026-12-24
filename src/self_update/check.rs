use std::env;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateCheckCache {
    pub checked_at_unix: u64,
    pub remote_commit: String,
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
}

impl Drop for UpdateCheckHandle {
    fn drop(&mut self) {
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

/// Removes the cached update check file so the next launch performs a fresh
/// check rather than comparing a newly installed binary against a stale SHA.
pub fn invalidate_cache() {
    if let Some(path) = update_check_cache_path() {
        let _ = invalidate_cache_at_path(&path);
    }
}

pub fn invalidate_cache_at_path(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

/// Evaluates whether the running build matches `remote_commit`.
/// Supports full SHA equality as well as short-prefix matching when a Cargo
/// git checkout provided only a 7+ character revision directory name.
pub fn evaluate_commit_match(info: &BuildInfo, remote_commit: &str) -> UpdateCheckOutcome {
    let remote = remote_commit.to_ascii_lowercase();
    let Some(raw_current) = info.commit else {
        return UpdateCheckOutcome::UnknownCurrentCommit {
            remote_commit: remote,
        };
    };
    let current = raw_current.to_ascii_lowercase();
    let matches = if current.len() == remote.len() {
        current == remote
    } else if current.len() >= 7 && current.len() < remote.len() {
        remote.starts_with(&current)
    } else {
        false
    };
    if matches {
        UpdateCheckOutcome::UpToDate {
            current_commit: current,
            remote_commit: remote,
        }
    } else {
        UpdateCheckOutcome::UpdateAvailable {
            current_commit: current,
            remote_commit: remote,
            current_dirty: info.dirty,
        }
    }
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

/// Runs `git ls-remote -- <repo_url> HEAD` with non-interactive settings,
/// process-group isolation, cancellation support, and a hard timeout.
pub fn fetch_remote_head(
    repo_url: &str,
    timeout: Duration,
    cancel: &LfsCancelToken,
) -> Result<String, String> {
    if cancel.is_cancelled() {
        return Err("Update check cancelled.".into());
    }

    let mut cmd = Command::new("git");
    sanitize_git_env(&mut cmd);
    cmd.env("GIT_TERMINAL_PROMPT", "0")
        .env_remove("GIT_ASKPASS")
        .env_remove("SSH_ASKPASS")
        .args(["-c", "credential.helper=", "ls-remote", "--", repo_url, "HEAD"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_isolated_process_group(&mut cmd);

    let mut child = cmd.spawn().map_err(|err| {
        if err.kind() == io::ErrorKind::NotFound {
            "Failed to run `git` (not found in PATH).".into()
        } else {
            format!("Failed to run `git ls-remote`: {err}")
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
                    return Err(format!(
                        "Timed out after {}s checking {repo_url}.",
                        timeout.as_secs()
                    ));
                }
                thread::sleep(POLL_INTERVAL);
            }
            Err(err) => {
                cancel.terminate_and_clear(&mut child);
                return Err(format!("Failed while waiting for `git ls-remote`: {err}"));
            }
        }
    };

    let stdout_bytes = stdout_handle
        .and_then(|rx| rx.recv_timeout(SUBPROCESS_STDERR_DRAIN_WAIT).ok())
        .unwrap_or_default();
    let stderr_bytes = finish_stderr(
        stderr_handle,
        SUBPROCESS_STDERR_CAP,
        SUBPROCESS_STDERR_DRAIN_WAIT,
    );
    let stderr_text = String::from_utf8_lossy(&stderr_bytes);

    if !status.success() {
        let detail = stderr_text.trim();
        if detail.is_empty() {
            return Err(format!("`git ls-remote` failed ({status})."));
        }
        return Err(format!("`git ls-remote` failed: {detail}"));
    }

    let stdout_text = String::from_utf8_lossy(&stdout_bytes);
    parse_ls_remote_head(&stdout_text)
}

/// Performs a live remote check, updates the on-disk cache on success, and
/// evaluates the result against the current binary's build metadata.
pub fn check_for_update_now(timeout: Duration, cancel: &LfsCancelToken) -> Result<UpdateCheckOutcome, String> {
    let remote_commit = fetch_remote_head(REPO_URL, timeout, cancel)?;
    if let Some(cache_path) = update_check_cache_path() {
        let cache = UpdateCheckCache {
            checked_at_unix: now_unix_secs(),
            remote_commit: remote_commit.clone(),
        };
        let _ = save_cache_to_path(&cache_path, &cache);
    }
    Ok(evaluate_commit_match(&build_info(), &remote_commit))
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

/// Starts the startup update check according to `enabled` and the 24h cache.
pub fn start_startup_update_check(enabled: bool, notifier: RepaintNotifier) -> StartupUpdateCheck {
    if !enabled {
        return StartupUpdateCheck::Disabled;
    }
    let now = now_unix_secs();
    if let Some(cache_path) = update_check_cache_path() {
        if let Some(cache) = load_cache_from_path(&cache_path) {
            if cache.is_fresh(now, UPDATE_CHECK_CACHE_TTL_SECS) {
                return StartupUpdateCheck::Cached(evaluate_commit_match(
                    &build_info(),
                    &cache.remote_commit,
                ));
            }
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
    fn evaluate_commit_match_handles_exact_prefix_mismatch_and_unknown() {
        let remote = "ff3a86d1234567890abcdef1234567890abcdef1";

        let exact = BuildInfo {
            version: "0.9.0",
            commit: Some(remote),
            dirty: false,
        };
        assert_eq!(
            evaluate_commit_match(&exact, remote),
            UpdateCheckOutcome::UpToDate {
                current_commit: remote.into(),
                remote_commit: remote.into(),
            }
        );

        let short_prefix = BuildInfo {
            version: "0.9.0",
            commit: Some("ff3a86d"),
            dirty: false,
        };
        assert_eq!(
            evaluate_commit_match(&short_prefix, remote),
            UpdateCheckOutcome::UpToDate {
                current_commit: "ff3a86d".into(),
                remote_commit: remote.into(),
            }
        );

        let older = BuildInfo {
            version: "0.9.0",
            commit: Some("aa8ee851234567890abcdef1234567890abcdef1"),
            dirty: true,
        };
        assert_eq!(
            evaluate_commit_match(&older, remote),
            UpdateCheckOutcome::UpdateAvailable {
                current_commit: "aa8ee851234567890abcdef1234567890abcdef1".into(),
                remote_commit: remote.into(),
                current_dirty: true,
            }
        );

        let unknown = BuildInfo {
            version: "0.9.0",
            commit: None,
            dirty: false,
        };
        assert_eq!(
            evaluate_commit_match(&unknown, remote),
            UpdateCheckOutcome::UnknownCurrentCommit {
                remote_commit: remote.into(),
            }
        );
    }

    #[test]
    fn cache_round_trip_and_freshness_window() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("contra").join("update-check.json");
        let cache = UpdateCheckCache {
            checked_at_unix: 1_700_000_000,
            remote_commit: "ff3a86d1234567890abcdef1234567890abcdef1".into(),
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

    #[test]
    fn fetch_remote_head_works_against_local_git_repo() {
        let dir = tempdir().unwrap();
        let repo = dir.path();
        let run = |args: &[&str]| {
            let status = Command::new("git")
                .arg("-C")
                .arg(repo)
                .args(args)
                .env("GIT_AUTHOR_NAME", "Test")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_NAME", "Test")
                .env("GIT_COMMITTER_EMAIL", "test@example.com")
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed");
        };
        run(&["init", "-q"]);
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
        let expected_sha = String::from_utf8(head_out.stdout)
            .unwrap()
            .trim()
            .to_ascii_lowercase();

        let cancel = LfsCancelToken::new();
        let fetched =
            fetch_remote_head(&repo.to_string_lossy(), Duration::from_secs(10), &cancel).unwrap();
        assert_eq!(fetched, expected_sha);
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
