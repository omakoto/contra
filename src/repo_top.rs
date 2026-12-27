use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use rayon::prelude::*;

use crate::git_vcs::{
    bytes_to_path_buf, configure_fast_process_group, configure_isolated_process_group,
    finish_stderr, git_command, git_literal_command, normalize_canonical_path, sanitize_git_env,
    spawn_stderr_collector, SHORT_HASH_ABBREV_ARG, SUBPROCESS_STDERR_CAP,
    SUBPROCESS_STDERR_DRAIN_WAIT,
};

const INITIAL_BATCH_CAPACITY: usize = 32;
const SCAN_FLUSH_INTERVAL: Duration = Duration::from_millis(80);
const MAX_MANIFEST_WALK_DEPTH: usize = 4;
const MAX_MANIFEST_WALK_ENTRIES: usize = 512;
const MAX_SYMREF_DEPTH: u8 = 8;
const MAX_SMALL_REF_FILE_BYTES: u64 = 4096;
const MAX_PACKED_REFS_BYTES: u64 = 16 * 1024 * 1024;
/// Maximum stdout bytes retained from `git show-ref` and nested-project status
/// checks while continuing to drain excess bytes so the child never blocks on a
/// full pipe.
const MAX_SCAN_STDOUT_BYTES: usize = 32 * 1024 * 1024;
/// Maximum stdout bytes retained when probing `HEAD` and the manifest ref with
/// `git rev-parse` (two SHA-256 OIDs plus the `--` separator fit comfortably).
const MAX_REV_PARSE_PROBE_BYTES: usize = 1024;
/// Grace period added to `.abfs.mount-details` mtime so index files rewritten
/// during an ABFS remount are not misclassified as locally modified.
const ABFS_REMOUNT_GRACE: Duration = Duration::from_secs(60);
/// Top-level Android workspace directories checked in the lowest-priority scan
/// tier because they are rarely modified relative to platform source trees.
const DEPRIORITIZED_TOP_DIRS: &[&str] = &[
    "developers",
    "development",
    "external",
    "kernel",
    "pdk",
    "prebuilts",
    "sdk",
    "toolchain",
];

/// Default user-configurable directories prioritized at the top of Android
/// `repo` workspace scans.
pub fn default_repo_frequently_modified_dirs() -> Vec<String> {
    vec![
        "frameworks/base".into(),
        "frameworks/native".into(),
        "cts".into(),
        "build".into(),
    ]
}

/// Parses a user-configured frequently-modified directory entry into normalized
/// relative path components, ignoring leading/trailing/repeated separators and
/// `.` segments. Returns `None` for empty entries, root/current-dir-only inputs,
/// or paths containing `..`.
fn parse_frequently_modified_dir_components(raw: &str) -> Option<Vec<&str>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut comps = Vec::new();
    for part in trimmed.split(['/', '\\']) {
        match part {
            "" | "." => {}
            ".." => return None,
            name => comps.push(name),
        }
    }
    (!comps.is_empty()).then_some(comps)
}

/// Validates a non-empty frequently-modified directory entry for settings UI
/// feedback. Empty/whitespace-only entries are allowed and ignored during scans.
pub fn validate_frequently_modified_dir(raw: &str) -> Result<(), &'static str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    if trimmed.split(['/', '\\']).any(|part| part == "..") {
        return Err("Directory path cannot contain '..'");
    }
    if parse_frequently_modified_dir_components(trimmed).is_some() {
        Ok(())
    } else {
        Err("Enter a repo-relative directory path (e.g. frameworks/base)")
    }
}
/// Git-dir markers indicating an in-progress merge, cherry-pick, revert, or rebase.
const IN_PROGRESS_GIT_STATES: &[&str] = &[
    "MERGE_HEAD",
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
    "REBASE_HEAD",
    "rebase-merge",
    "rebase-apply",
];
/// Workspace files written by `repo sync` whose latest mtime estimates when
/// the checkout last completed a sync.
const REPO_SYNC_MTIME_MARKERS: &[&str] = &[
    "manifests.git/config",
    "project.list",
    ".repo_checkouttimes.json",
    ".repo_localsyncstate.json",
];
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
    /// `true` when `HEAD` exists and its commit SHA does not match the manifest
    /// tracking ref (or any `refs/remotes/*` ref when no manifest ref exists).
    pub head_not_remote: bool,
    /// Number of commits reachable from `HEAD` ahead of `compare_ref` (or all
    /// `refs/remotes/*` refs when `compare_ref` is `None`).
    pub local_commits: usize,
    /// Manifest tracking ref (`refs/remotes/m/<branch>`) used for HEAD comparison
    /// and local commit counting when present in this project.
    pub compare_ref: Option<String>,
    /// `true` when `compare_ref` is `None` and the project has no `refs/remotes/*`
    /// refs, so `HEAD` was compared against `refs/tags/*`.
    pub used_tags_fallback: bool,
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
            compare_ref: None,
            used_tags_fallback: false,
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

#[cfg_attr(test, derive(Debug))]
pub enum RepoScanEvent {
    /// Emitted as soon as project discovery (`.repo/project.list` or `repo list -p`)
    /// finishes with all project paths sorted alphabetically.
    ProjectsListed { paths: Vec<PathBuf> },
    /// Incremental batch of inspected project statuses keyed by index into `ProjectsListed::paths`.
    /// Projects whose `HEAD` differs from the manifest/remote ref may emit an
    /// intermediate entry with `scanned == false` as soon as ref/commit inspection
    /// completes, followed by a final entry with `scanned == true` once `git status`
    /// finishes.
    Batch {
        updates: Vec<(usize, RepoProjectStatus)>,
    },
    /// All projects have been inspected.
    Finished { elapsed_ms: f32 },
    /// Fatal error preventing workspace listing (e.g., `repo` missing or non-zero exit).
    Error(String),
}

struct TrackedPid {
    pid: u32,
    kill_group: bool,
    terminated: bool,
}

fn remove_pid_locked(guard: &mut Vec<TrackedPid>, pid: u32) {
    if let Some(pos) = guard.iter().position(|e| e.pid == pid) {
        guard.swap_remove(pos);
    }
}

/// Lightweight cancellation token for read-only `repo`/`git` scan commands.
/// Spawns children without `pre_exec`/`setsid` so Linux uses `posix_spawn`
/// (`vfork`) instead of `fork()`, avoiding kernel `mmap_lock` and COW stalls
/// on the GUI / Mesa `llvmpipe` threads while still killing individual active
/// child PIDs on cancel.
pub struct RepoCancelToken {
    cancelled: AtomicBool,
    active_pids: Mutex<Vec<TrackedPid>>,
}

impl Default for RepoCancelToken {
    fn default() -> Self {
        Self::new()
    }
}

impl RepoCancelToken {
    pub fn new() -> Self {
        Self {
            cancelled: AtomicBool::new(false),
            active_pids: Mutex::new(Vec::new()),
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        let mut guard = self.active_pids.lock().unwrap_or_else(|e| e.into_inner());
        for entry in guard.iter_mut() {
            if !entry.terminated {
                entry.terminated = true;
                if entry.kill_group {
                    kill_process_group(entry.pid);
                } else {
                    kill_single_pid(entry.pid);
                }
            }
        }
    }

    /// Registers `pid` if cancellation has not been requested. When already
    /// cancelled, returns `false` without signaling `pid` so the caller can
    /// terminate its owned `Child` handle directly with zero PID-reuse risk.
    fn register_pid(&self, pid: u32) -> bool {
        self.register_pid_with_mode(pid, false)
    }

    fn register_pid_with_mode(&self, pid: u32, kill_group: bool) -> bool {
        let mut guard = self.active_pids.lock().unwrap_or_else(|e| e.into_inner());
        if self.cancelled.load(Ordering::SeqCst) {
            return false;
        }
        guard.push(TrackedPid {
            pid,
            kill_group,
            terminated: false,
        });
        true
    }

    fn terminate_and_clear(&self, child: &mut Child) {
        let pid = child.id();
        let kill_group = {
            let mut guard = self.active_pids.lock().unwrap_or_else(|e| e.into_inner());
            let is_group = guard
                .iter()
                .find(|e| e.pid == pid)
                .is_some_and(|e| e.kill_group);
            remove_pid_locked(&mut guard, pid);
            is_group
        };
        if kill_group {
            kill_process_group(pid);
        }
        let _ = child.kill();
        let _ = child.wait();
    }

    /// Reaps `child` while removing its PID atomically under `active_pids` so
    /// `cancel()` can never signal a reused PID. Uses short exponential backoff
    /// after pipes have already reached EOF so fast commands incur zero sleep.
    fn wait_and_clear(&self, child: &mut Child) -> io::Result<Option<ExitStatus>> {
        let pid = child.id();
        let mut sleep_ms = 1u64;
        loop {
            if self.is_cancelled() {
                self.terminate_and_clear(child);
                return Ok(None);
            }
            let status_opt = {
                let mut guard = self.active_pids.lock().unwrap_or_else(|e| e.into_inner());
                match child.try_wait() {
                    Ok(Some(status)) => {
                        remove_pid_locked(&mut guard, pid);
                        Some(status)
                    }
                    Ok(None) => None,
                    Err(err) => {
                        // Signal the isolated process group before removing `pid` from
                        // `active_pids` and before reaping so grandchildren cannot escape
                        // and `pid` cannot be reused first.
                        if guard.iter().any(|e| e.pid == pid && e.kill_group) {
                            kill_process_group(pid);
                        }
                        remove_pid_locked(&mut guard, pid);
                        drop(guard);
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(err);
                    }
                }
            };
            if let Some(status) = status_opt {
                return Ok((!self.is_cancelled()).then_some(status));
            }
            thread::sleep(Duration::from_millis(sleep_ms));
            sleep_ms = (sleep_ms * 2).min(10);
        }
    }
}

fn kill_process_group(pid: u32) {
    #[cfg(unix)]
    {
        extern "C" {
            fn kill(pid: std::ffi::c_int, sig: std::ffi::c_int) -> std::ffi::c_int;
        }
        const SIGKILL: std::ffi::c_int = 9;
        if let Ok(raw_pid) = std::ffi::c_int::try_from(pid) {
            if raw_pid > 0 {
                // SAFETY: `pid` is tracked in `active_pids` prior to reaping and was
                // started in its own session/process group via `setsid()`.
                unsafe {
                    kill(-raw_pid, SIGKILL);
                }
            }
        }
    }
    #[cfg(not(unix))]
    kill_single_pid(pid);
}

fn kill_single_pid(pid: u32) {
    #[cfg(unix)]
    {
        extern "C" {
            fn kill(pid: std::ffi::c_int, sig: std::ffi::c_int) -> std::ffi::c_int;
        }
        const SIGKILL: std::ffi::c_int = 9;
        if let Ok(raw_pid) = std::ffi::c_int::try_from(pid) {
            if raw_pid > 0 {
                // SAFETY: `pid` is tracked in `active_pids` prior to reaping, and positive
                // `raw_pid` signals only that individual child process (never a process group).
                unsafe {
                    kill(raw_pid, SIGKILL);
                }
            }
        }
    }
    #[cfg(windows)]
    {
        use std::ffi::c_void;
        const PROCESS_TERMINATE: u32 = 0x0001;
        extern "system" {
            fn OpenProcess(desired_access: u32, inherit_handle: i32, process_id: u32)
                -> *mut c_void;
            fn TerminateProcess(process: *mut c_void, exit_code: u32) -> i32;
            fn CloseHandle(object: *mut c_void) -> i32;
        }
        if pid > 0 {
            // SAFETY: `pid` is tracked in `active_pids` prior to reaping, so terminating
            // synchronously while the lock is held cannot race with PID reuse.
            unsafe {
                let handle = OpenProcess(PROCESS_TERMINATE, 0, pid);
                if !handle.is_null() {
                    let _ = TerminateProcess(handle, 1);
                    let _ = CloseHandle(handle);
                }
            }
        }
    }
    #[cfg(not(any(unix, windows)))]
    let _ = pid;
}

/// Spawns `cmd` while retrying transient `ETXTBSY` (possible on Linux when
/// another thread briefly `fork()`s while a freshly written script is closed).
fn spawn_with_etxtbsy_retry(
    cmd: &mut Command,
    cancel: &RepoCancelToken,
) -> io::Result<Option<Child>> {
    let mut attempts = 0u8;
    loop {
        match cmd.spawn() {
            Ok(child) => return Ok(Some(child)),
            Err(err) if err.kind() == io::ErrorKind::ExecutableFileBusy && attempts < 5 => {
                if cancel.is_cancelled() {
                    return Ok(None);
                }
                attempts += 1;
                thread::sleep(Duration::from_millis(5));
            }
            Err(err) => return Err(err),
        }
    }
}

#[derive(Clone, Copy)]
enum StdoutLimit {
    /// Capture all stdout bytes without a cap.
    Unbounded,
    /// Retain at most `usize` bytes, draining and discarding any excess so the
    /// child can exit cleanly without blocking on a full pipe.
    DrainExcess(usize),
    /// Retain at most `usize` bytes and stop reading once an extra byte arrives
    /// so the caller can terminate an oversized subprocess immediately.
    StopOnOverflow(usize),
}

struct CappedOutput {
    status: ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    stdout_truncated: bool,
}

#[cfg(unix)]
struct DrainedPipes {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    stdout_truncated: bool,
}

/// Appends `data` to `buf` according to `limit`, setting `truncated` whenever
/// any byte is dropped. Returns `true` when the caller should stop reading early.
fn append_stdout_chunk(
    buf: &mut Vec<u8>,
    data: &[u8],
    limit: StdoutLimit,
    truncated: &mut bool,
) -> bool {
    let (max_bytes, stop_early) = match limit {
        StdoutLimit::Unbounded => {
            buf.extend_from_slice(data);
            return false;
        }
        StdoutLimit::DrainExcess(max_bytes) => (max_bytes, false),
        StdoutLimit::StopOnOverflow(max_bytes) => (max_bytes, true),
    };
    let room = max_bytes.saturating_sub(buf.len());
    if data.len() <= room {
        buf.extend_from_slice(data);
        false
    } else {
        buf.extend_from_slice(&data[..room]);
        *truncated = true;
        stop_early
    }
}

/// Runs a read-only subprocess using `posix_spawn` (no `pre_exec`/`fork`) while
/// concurrently draining both stdout and stderr without extra threads on Unix.
fn run_fast_cancellable_output(
    cmd: &mut Command,
    cancel: &RepoCancelToken,
) -> io::Result<Option<std::process::Output>> {
    Ok(
        run_fast_cancellable_output_capped(cmd, None, cancel)?.map(|out| std::process::Output {
            status: out.status,
            stdout: out.stdout,
            stderr: out.stderr,
        }),
    )
}

/// Like [`run_fast_cancellable_output`], optionally capping retained stdout bytes
/// at `max_stdout` while continuing to drain any excess so the child never blocks
/// on a full pipe.
fn run_fast_cancellable_output_capped(
    cmd: &mut Command,
    max_stdout: Option<usize>,
    cancel: &RepoCancelToken,
) -> io::Result<Option<CappedOutput>> {
    if cancel.is_cancelled() {
        return Ok(None);
    }
    let limit = max_stdout.map_or(StdoutLimit::Unbounded, StdoutLimit::DrainExcess);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let Some(mut child) = spawn_with_etxtbsy_retry(cmd, cancel)? else {
        return Ok(None);
    };
    if !cancel.register_pid(child.id()) {
        cancel.terminate_and_clear(&mut child);
        return Ok(None);
    }

    #[cfg(unix)]
    {
        let drained = match drain_pipes_poll(child.stdout.take(), child.stderr.take(), limit, cancel)
        {
            Ok(Some(drained)) => drained,
            Ok(None) => {
                cancel.terminate_and_clear(&mut child);
                return Ok(None);
            }
            Err(err) => {
                cancel.terminate_and_clear(&mut child);
                if cancel.is_cancelled() {
                    return Ok(None);
                }
                return Err(err);
            }
        };
        let Some(status) = cancel.wait_and_clear(&mut child)? else {
            return Ok(None);
        };
        Ok(Some(CappedOutput {
            status,
            stdout: drained.stdout,
            stderr: drained.stderr,
            stdout_truncated: drained.stdout_truncated,
        }))
    }

    #[cfg(not(unix))]
    {
        let stderr_collector = child
            .stderr
            .take()
            .and_then(|stderr| spawn_stderr_collector(stderr, SUBPROCESS_STDERR_CAP));
        let (stdout, stdout_truncated) = if let Some(mut pipe) = child.stdout.take() {
            match read_stdout_with_limit(&mut pipe, limit, cancel) {
                Ok(pair) => pair,
                Err(err) => {
                    drop(pipe);
                    cancel.terminate_and_clear(&mut child);
                    let _ = finish_stderr(
                        stderr_collector,
                        SUBPROCESS_STDERR_CAP,
                        SUBPROCESS_STDERR_DRAIN_WAIT,
                    );
                    if cancel.is_cancelled() {
                        return Ok(None);
                    }
                    return Err(err);
                }
            }
        } else {
            (Vec::new(), false)
        };
        let Some(status) = cancel.wait_and_clear(&mut child)? else {
            let _ = finish_stderr(
                stderr_collector,
                SUBPROCESS_STDERR_CAP,
                SUBPROCESS_STDERR_DRAIN_WAIT,
            );
            return Ok(None);
        };
        let stderr = finish_stderr(
            stderr_collector,
            SUBPROCESS_STDERR_CAP,
            SUBPROCESS_STDERR_DRAIN_WAIT,
        );
        Ok(Some(CappedOutput {
            status,
            stdout,
            stderr,
            stdout_truncated,
        }))
    }
}

#[cfg(not(unix))]
fn read_stdout_with_limit(
    pipe: &mut std::process::ChildStdout,
    limit: StdoutLimit,
    cancel: &RepoCancelToken,
) -> io::Result<(Vec<u8>, bool)> {
    let mut buf = Vec::new();
    let mut truncated = false;
    let mut chunk = [0u8; 8192];
    loop {
        if cancel.is_cancelled() {
            break;
        }
        match pipe.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if append_stdout_chunk(&mut buf, &chunk[..n], limit, &mut truncated) {
                    break;
                }
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok((buf, truncated))
}

#[cfg(unix)]
fn drain_pipes_poll(
    mut stdout: Option<std::process::ChildStdout>,
    mut stderr: Option<std::process::ChildStderr>,
    stdout_limit: StdoutLimit,
    cancel: &RepoCancelToken,
) -> io::Result<Option<DrainedPipes>> {
    use std::ffi::{c_int, c_short};
    use std::os::fd::AsRawFd;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct PollFd {
        fd: c_int,
        events: c_short,
        revents: c_short,
    }

    #[cfg(target_os = "linux")]
    type Nfds = std::ffi::c_ulong;
    #[cfg(not(target_os = "linux"))]
    type Nfds = std::ffi::c_uint;

    extern "C" {
        fn poll(fds: *mut PollFd, nfds: Nfds, timeout: c_int) -> c_int;
    }

    const POLLIN: c_short = 0x0001;
    const POLLNVAL: c_short = 0x0020;

    let mut out_buf = Vec::new();
    let mut err_buf = Vec::new();
    let mut stdout_truncated = false;
    let mut chunk = [0u8; 8192];

    while stdout.is_some() || stderr.is_some() {
        if cancel.is_cancelled() {
            return Ok(None);
        }
        let mut fds = [
            PollFd {
                fd: -1,
                events: 0,
                revents: 0,
            };
            2
        ];
        let mut nfds = 0usize;
        let out_slot = stdout.as_ref().map(|p| {
            let slot = nfds;
            fds[slot] = PollFd {
                fd: p.as_raw_fd(),
                events: POLLIN,
                revents: 0,
            };
            nfds += 1;
            slot
        });
        let err_slot = stderr.as_ref().map(|p| {
            let slot = nfds;
            fds[slot] = PollFd {
                fd: p.as_raw_fd(),
                events: POLLIN,
                revents: 0,
            };
            nfds += 1;
            slot
        });

        // SAFETY: `fds` holds `nfds` valid `PollFd` entries owned by `stdout`/`stderr`.
        let rc = unsafe { poll(fds.as_mut_ptr(), nfds as Nfds, 50) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if rc == 0 {
            continue;
        }

        if let Some(slot) = out_slot {
            let rev = fds[slot].revents;
            if rev & POLLNVAL != 0 {
                stdout = None;
            } else if rev != 0 {
                if let Some(pipe) = stdout.as_mut() {
                    match pipe.read(&mut chunk) {
                        Ok(0) => stdout = None,
                        Ok(n) => {
                            if append_stdout_chunk(
                                &mut out_buf,
                                &chunk[..n],
                                stdout_limit,
                                &mut stdout_truncated,
                            ) {
                                break;
                            }
                        }
                        Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                        Err(err) => return Err(err),
                    }
                }
            }
        }
        if let Some(slot) = err_slot {
            let rev = fds[slot].revents;
            if rev & POLLNVAL != 0 {
                stderr = None;
            } else if rev != 0 {
                if let Some(pipe) = stderr.as_mut() {
                    match pipe.read(&mut chunk) {
                        Ok(0) => stderr = None,
                        Ok(n) => {
                            // Keep draining all stderr bytes so the child never blocks on a
                            // full pipe, while bounding retained bytes to `SUBPROCESS_STDERR_CAP`.
                            let room = SUBPROCESS_STDERR_CAP.saturating_sub(err_buf.len());
                            if room > 0 {
                                err_buf.extend_from_slice(&chunk[..n.min(room)]);
                            }
                        }
                        Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                        Err(err) => return Err(err),
                    }
                }
            }
        }
    }

    Ok(Some(DrainedPipes {
        stdout: out_buf,
        stderr: err_buf,
        stdout_truncated,
    }))
}

pub struct RepoScanHandle {
    pub rx: Receiver<RepoScanEvent>,
    cancel: Arc<RepoCancelToken>,
}

impl RepoScanHandle {
    #[cfg(test)]
    pub(crate) fn from_rx(rx: Receiver<RepoScanEvent>) -> Self {
        Self {
            rx,
            cancel: Arc::new(RepoCancelToken::new()),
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
        return Err(format!("Path is not a directory: {}", dir.display()));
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

fn resolve_against_cwd(dir: &Path, cwd: Option<&Path>) -> PathBuf {
    if dir.as_os_str().is_empty() || dir.is_absolute() {
        dir.to_path_buf()
    } else if let Some(base) = cwd {
        base.join(dir)
    } else {
        dir.to_path_buf()
    }
}

/// Resolves the Android `repo` workspace root for `--repo` / `--repo-top`:
/// 1. If an explicit `--repo-top <DIR>` was provided, validates and resolves it directly.
/// 2. Otherwise checks `$ANDROID_BUILD_TOP` first (if set and non-empty).
/// 3. Falls back to walking up from `cwd` to find an enclosing `.repo/` directory.
pub fn resolve_android_repo_top(
    explicit_dir: Option<&Path>,
    android_build_top: Option<&OsStr>,
    cwd: Option<&Path>,
) -> Result<PathBuf, String> {
    if let Some(dir) = explicit_dir {
        let resolved = resolve_against_cwd(dir, cwd);
        return find_android_repo_top(&resolved);
    }
    let env_dir = android_build_top
        .filter(|v| !v.is_empty())
        .map(Path::new);
    match env_dir {
        Some(dir) => {
            let resolved = resolve_against_cwd(dir, cwd);
            match find_android_repo_top(&resolved) {
                Ok(root) => Ok(root),
                Err(env_err) => match cwd {
                    Some(cwd_dir) => find_android_repo_top(cwd_dir).map_err(|cwd_err| {
                        format!(
                            "ANDROID_BUILD_TOP ({}) is not a valid Android repo workspace ({env_err}); fallback from cwd also failed: {cwd_err}",
                            dir.display()
                        )
                    }),
                    None => Err(format!(
                        "ANDROID_BUILD_TOP ({}) is not a valid Android repo workspace ({env_err}), and current directory could not be determined.",
                        dir.display()
                    )),
                },
            }
        }
        None => match cwd {
            Some(cwd_dir) => find_android_repo_top(cwd_dir),
            None => Err(
                "ANDROID_BUILD_TOP is not set and current working directory could not be determined."
                    .into(),
            ),
        },
    }
}

/// Validates and normalizes one raw project-list line into a repo-relative
/// `PathBuf`, rejecting empty/whitespace-only lines, interior NUL bytes,
/// absolute paths, `..` traversals, and `.repo`.
fn sanitize_repo_project_path(raw_line: &[u8]) -> Option<PathBuf> {
    let line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
    if line.is_empty() || line.iter().all(u8::is_ascii_whitespace) || line.contains(&0) {
        return None;
    }
    let path = bytes_to_path_buf(line);
    let mut normalized = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(name) => {
                if normalized.as_os_str().is_empty() && name == ".repo" {
                    return None;
                }
                normalized.push(name);
            }
            Component::RootDir | Component::Prefix(_) | Component::ParentDir => return None,
        }
    }
    (!normalized.as_os_str().is_empty()).then_some(normalized)
}

/// Parses raw `repo list -p` or `.repo/project.list` output into a sorted,
/// deduplicated list of validated repo-relative project paths, rejecting
/// absolute paths, `..` traversals, NUL bytes, and `.repo` itself.
pub fn parse_repo_list_bytes(stdout: &[u8]) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = stdout
        .split(|&b| b == b'\n')
        .filter_map(sanitize_repo_project_path)
        .collect();
    paths.sort();
    paths.dedup();
    paths
}

/// Strict parser for `.repo/project.list`: returns `None` if any non-empty line
/// fails relative-path validation so callers fall back to `repo list -p`.
fn parse_repo_list_bytes_strict(stdout: &[u8]) -> Option<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for raw_line in stdout.split(|&b| b == b'\n') {
        let trimmed = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        if trimmed.is_empty() || trimmed.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        paths.push(sanitize_repo_project_path(trimmed)?);
    }
    paths.sort();
    paths.dedup();
    Some(paths)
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
#[cfg(test)]
pub fn parse_porcelain_z_status(stdout: &[u8]) -> (Option<String>, usize) {
    parse_porcelain_z_status_in(stdout, None, &[], &RepoCancelToken::new()).unwrap_or((None, 0))
}

/// Checks whether an untracked intermediate directory `rel_dir` (which strictly
/// encloses at least one entry in `nested_projects`) contains only nested `repo`
/// projects or direct nested Git repositories, respecting `.gitignore`.
/// Inspects only the ancestor directory levels along `nested_projects` prefixes
/// and stops on the first unignored candidate so huge unrelated sibling trees
/// (such as build output folders) are neither walked nor drained.
/// Returns `None` if cancelled, and fails safe (`Some(false)`) when I/O or `git`
/// fails.
fn dir_contains_only_nested_untracked(
    project_root: &Path,
    rel_dir: &Path,
    nested_projects: &[PathBuf],
    cancel: &RepoCancelToken,
) -> Option<bool> {
    let mut nested_set: HashSet<&Path> = HashSet::new();
    for child in nested_projects {
        if child.starts_with(rel_dir) {
            nested_set.insert(child.as_path());
        }
    }
    let mut ancestor_set: HashSet<PathBuf> = HashSet::new();
    ancestor_set.insert(rel_dir.to_path_buf());
    for &child in &nested_set {
        // Skip nested projects that live inside an already-nested project so we
        // do not enumerate inside an enclosed repository.
        if child
            .ancestors()
            .skip(1)
            .take_while(|anc| anc.starts_with(rel_dir))
            .any(|anc| nested_set.contains(anc))
        {
            continue;
        }
        let mut cur = child.parent();
        while let Some(anc) = cur {
            if !anc.starts_with(rel_dir) || !ancestor_set.insert(anc.to_path_buf()) {
                break;
            }
            cur = anc.parent();
        }
    }
    let mut ancestors: Vec<PathBuf> = ancestor_set.iter().cloned().collect();
    ancestors.sort_by_key(|p| p.components().count());

    const NESTED_PROBE_BATCH: usize = 256;
    const NESTED_PROBE_MAX_ENTRIES: usize = 16_384;
    let mut pending_dirs: Vec<PathBuf> = Vec::new();
    let mut batch: Vec<PathBuf> = Vec::new();
    let mut budget = NESTED_PROBE_MAX_ENTRIES;
    let mut pruned_prefixes: Vec<&Path> = Vec::new();

    for anc in &ancestors {
        if cancel.is_cancelled() {
            return None;
        }
        if pruned_prefixes.iter().any(|p| anc.starts_with(p)) {
            continue;
        }
        let anc_abs = crate::join_git_rel_path(project_root, anc);
        let meta = match fs::symlink_metadata(&anc_abs) {
            Ok(meta) => meta,
            // An unsynced manifest entry can list a parent directory that does
            // not exist on disk; ignore missing directories and fail safe on errors.
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => return Some(false),
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            // Never traverse symlinked or non-directory ancestors; probe the entry
            // itself so an unignored entry flags dirty while a gitignored one stays clean.
            if budget == 0 {
                return Some(false);
            }
            budget -= 1;
            batch.push(anc.clone());
            if batch.len() >= NESTED_PROBE_BATCH {
                if !probe_untracked_candidates(project_root, &batch, cancel, &mut pending_dirs)? {
                    return Some(false);
                }
                batch.clear();
            }
            pruned_prefixes.push(anc.as_path());
            continue;
        }
        if anc != rel_dir && has_valid_nested_git(&anc_abs) {
            pruned_prefixes.push(anc.as_path());
            continue;
        }
        if !scan_dir_for_untracked_probe(
            project_root,
            anc,
            &anc_abs,
            &nested_set,
            &ancestor_set,
            cancel,
            &mut budget,
            NESTED_PROBE_BATCH,
            &mut batch,
            &mut pending_dirs,
        )? {
            return Some(false);
        }
    }
    if !batch.is_empty() {
        if !probe_untracked_candidates(project_root, &batch, cancel, &mut pending_dirs)? {
            return Some(false);
        }
        batch.clear();
    }

    // Descend lazily into directories reported by `git ls-files --directory` in
    // small batches so unlisted nested Git repositories (e.g. `a/sub/manual/.git`)
    // remain clean while huge untracked sibling trees short-circuit on the first batch.
    while let Some(dir) = pending_dirs.pop() {
        let dir_abs = crate::join_git_rel_path(project_root, &dir);
        if !scan_dir_for_untracked_probe(
            project_root,
            &dir,
            &dir_abs,
            &nested_set,
            &ancestor_set,
            cancel,
            &mut budget,
            NESTED_PROBE_BATCH,
            &mut batch,
            &mut pending_dirs,
        )? {
            return Some(false);
        }
        if !batch.is_empty() {
            if !probe_untracked_candidates(project_root, &batch, cancel, &mut pending_dirs)? {
                return Some(false);
            }
            batch.clear();
        }
    }
    Some(true)
}

fn has_valid_nested_git(dir_abs: &Path) -> bool {
    let dot_git = dir_abs.join(".git");
    let Ok(meta) = fs::symlink_metadata(&dot_git) else {
        return false;
    };
    if meta.file_type().is_dir() {
        dot_git.join("HEAD").exists() && dot_git.join("objects").is_dir()
    } else if meta.file_type().is_file() {
        read_small_text_file(&dot_git, MAX_SMALL_REF_FILE_BYTES).is_some_and(|raw| {
            raw.strip_prefix("gitdir:")
                .and_then(|rest| rest.lines().next())
                .is_some_and(|target| !target.trim().is_empty())
        })
    } else {
        false
    }
}

#[allow(clippy::too_many_arguments)]
fn scan_dir_for_untracked_probe(
    project_root: &Path,
    dir_rel: &Path,
    dir_abs: &Path,
    nested_set: &HashSet<&Path>,
    ancestor_set: &HashSet<PathBuf>,
    cancel: &RepoCancelToken,
    budget: &mut usize,
    batch_size: usize,
    batch: &mut Vec<PathBuf>,
    pending_dirs: &mut Vec<PathBuf>,
) -> Option<bool> {
    if cancel.is_cancelled() {
        return None;
    }
    if *budget == 0 {
        return Some(false);
    }
    *budget -= 1;
    let entries = match fs::read_dir(dir_abs) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Some(true),
        Err(_) => return Some(false),
    };
    for item in entries {
        if cancel.is_cancelled() {
            return None;
        }
        if *budget == 0 {
            return Some(false);
        }
        *budget -= 1;
        let Ok(entry) = item else {
            return Some(false);
        };
        let child_rel = dir_rel.join(entry.file_name());
        if nested_set.contains(child_rel.as_path()) || ancestor_set.contains(&child_rel) {
            continue;
        }
        let is_dir = entry.file_type().is_ok_and(|ft| ft.is_dir());
        if is_dir && has_valid_nested_git(&crate::join_git_rel_path(project_root, &child_rel)) {
            continue;
        }
        batch.push(child_rel);
        if batch.len() >= batch_size {
            if !probe_untracked_candidates(project_root, batch, cancel, pending_dirs)? {
                return Some(false);
            }
            batch.clear();
        }
    }
    Some(true)
}

/// Checks `candidates` with `git ls-files --others --exclude-standard --directory`.
/// Returns `None` on cancellation, `Some(false)` if any untracked non-directory
/// entry is found (or an error/truncation occurs), and `Some(true)` after queueing
/// any reported subdirectories into `pending_dirs`.
fn probe_untracked_candidates(
    project_root: &Path,
    candidates: &[PathBuf],
    cancel: &RepoCancelToken,
    pending_dirs: &mut Vec<PathBuf>,
) -> Option<bool> {
    const MAX_PROBE_STDOUT_BYTES: usize = 256 * 1024;
    let candidate_refs: Vec<&Path> = candidates.iter().map(PathBuf::as_path).collect();
    for chunk in crate::git_vcs::chunk_paths_for_argv(&candidate_refs) {
        let mut cmd = git_literal_command(project_root);
        cmd.args([
            "ls-files",
            "--others",
            "--exclude-standard",
            "--directory",
            "--no-empty-directory",
            "-z",
            "--",
        ]);
        for path in chunk {
            cmd.arg(path);
        }
        let (stdout, truncated) =
            match run_fast_cancellable_stdout(&mut cmd, cancel, MAX_PROBE_STDOUT_BYTES) {
                Ok(Some(pair)) => pair,
                Ok(None) => return None,
                Err(_) => return Some(false),
            };
        if truncated {
            return Some(false);
        }
        for rec in stdout.split(|&b| b == 0) {
            if rec.is_empty() {
                continue;
            }
            if let Some(dir_bytes) = rec.strip_suffix(b"/") {
                pending_dirs.push(bytes_to_path_buf(dir_bytes));
            } else {
                return Some(false);
            }
        }
    }
    Some(true)
}

fn run_fast_cancellable_stdout(
    cmd: &mut Command,
    cancel: &RepoCancelToken,
    max_bytes: usize,
) -> io::Result<Option<(Vec<u8>, bool)>> {
    if cancel.is_cancelled() {
        return Ok(None);
    }
    configure_fast_process_group(cmd);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let Some(mut child) = spawn_with_etxtbsy_retry(cmd, cancel)? else {
        return Ok(None);
    };
    if !cancel.register_pid_with_mode(child.id(), true) {
        kill_process_group(child.id());
        cancel.terminate_and_clear(&mut child);
        return Ok(None);
    }
    #[cfg(unix)]
    let read_res = match drain_pipes_poll(
        child.stdout.take(),
        None,
        StdoutLimit::StopOnOverflow(max_bytes),
        cancel,
    ) {
        Ok(Some(d)) => Ok(Some((d.stdout, d.stdout_truncated))),
        Ok(None) => Ok(None),
        Err(err) => Err(err),
    };
    #[cfg(not(unix))]
    let read_res = if let Some(mut pipe) = child.stdout.take() {
        let res = read_stdout_with_limit(&mut pipe, StdoutLimit::StopOnOverflow(max_bytes), cancel);
        drop(pipe);
        res.map(Some)
    } else {
        Ok(Some((Vec::new(), false)))
    };

    let (stdout, truncated) = match read_res {
        Ok(Some(pair)) => pair,
        Ok(None) => {
            cancel.terminate_and_clear(&mut child);
            return Ok(None);
        }
        Err(err) => {
            cancel.terminate_and_clear(&mut child);
            return if cancel.is_cancelled() {
                Ok(None)
            } else {
                Err(err)
            };
        }
    };
    if truncated {
        cancel.terminate_and_clear(&mut child);
        return if cancel.is_cancelled() {
            Ok(None)
        } else {
            Ok(Some((stdout, true)))
        };
    }
    let Some(status) = cancel.wait_and_clear(&mut child)? else {
        return Ok(None);
    };
    if status.success() {
        Ok(Some((stdout, false)))
    } else {
        Err(io::Error::other("git ls-files failed"))
    }
}

fn parse_porcelain_z_status_in(
    stdout: &[u8],
    project_abs: Option<&Path>,
    nested_projects: &[PathBuf],
    cancel: &RepoCancelToken,
) -> Option<(Option<String>, usize)> {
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
        let is_rename_or_copy = matches!(rec[0], b'R' | b'C') || matches!(rec[1], b'R' | b'C');
        // Skip untracked nested Git repositories so parent projects are not falsely
        // flagged dirty. When a directory wraps a deeper nested `repo` project,
        // probe its sibling entries via `read_dir` and `git ls-files` so stray files
        // are still counted without enumerating huge untracked trees.
        if let Some(dir_bytes) = rec.strip_prefix(b"?? ").and_then(|p| p.strip_suffix(b"/")) {
            let rel_path = bytes_to_path_buf(dir_bytes);
            let is_exact_nested = nested_projects.iter().any(|child| child == &rel_path);
            let is_direct_nested_git = project_abs
                .is_some_and(|root| has_valid_nested_git(&crate::join_git_rel_path(root, &rel_path)));
            if is_exact_nested || is_direct_nested_git {
                continue;
            }
            let wraps_nested = nested_projects
                .iter()
                .any(|child| child != &rel_path && child.starts_with(&rel_path));
            if wraps_nested {
                if let Some(root) = project_abs {
                    if dir_contains_only_nested_untracked(root, &rel_path, nested_projects, cancel)?
                    {
                        continue;
                    }
                }
            }
        }
        dirty_files += 1;
        // Rename/copy porcelain -z entries emit a second NUL-terminated source path.
        if is_rename_or_copy {
            let _ = parts.next();
        }
    }
    Some((branch, dirty_files))
}

fn run_git_dir_trimmed(git_dir: &Path, args: &[&str], cancel: &RepoCancelToken) -> Option<String> {
    let mut cmd = Command::new("git");
    sanitize_git_env(&mut cmd);
    cmd.arg("--git-dir").arg(git_dir).args(args);
    let out = run_fast_cancellable_output(&mut cmd, cancel).ok()??;
    if !out.status.success() {
        return None;
    }
    let raw = String::from_utf8(out.stdout).ok()?;
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn manifest_remote_ref_from_merge(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let branch = trimmed.strip_prefix("refs/heads/").unwrap_or(trimmed);
    if !is_safe_relative_git_ref(branch) {
        None
    } else {
        Some(format!("refs/remotes/m/{branch}"))
    }
}

/// Resolves the active `repo` manifest tracking ref (`refs/remotes/m/<branch>`)
/// from `.repo/manifests.git` when present. Checks `branch.default.merge` first
/// (standard `repo`), then the active symbolic `HEAD` branch's merge target
/// (ABFS workspaces configure `[branch "<name>"]` rather than `[branch "default"]`),
/// and finally `repo.syncstate.branch.default.merge`.
fn detect_manifest_remote_ref(repo_top: &Path, cancel: &RepoCancelToken) -> Option<String> {
    if cancel.is_cancelled() {
        return None;
    }
    let manifests_git = repo_top.join(".repo").join("manifests.git");
    if !manifests_git.is_dir() {
        return None;
    }
    if let Some(merge) = run_git_dir_trimmed(
        &manifests_git,
        &["config", "--local", "--get", "branch.default.merge"],
        cancel,
    ) {
        return manifest_remote_ref_from_merge(&merge);
    }
    if let Some(head_ref) =
        run_git_dir_trimmed(&manifests_git, &["symbolic-ref", "-q", "HEAD"], cancel)
    {
        if let Some(head_branch) = local_branch_name(&head_ref) {
            if head_branch != "default" && !head_branch.contains('\0') {
                let key = format!("branch.{head_branch}.merge");
                if let Some(merge) = run_git_dir_trimmed(
                    &manifests_git,
                    &["config", "--local", "--get", &key],
                    cancel,
                ) {
                    return manifest_remote_ref_from_merge(&merge);
                }
            }
        }
    }
    let sync_merge = run_git_dir_trimmed(
        &manifests_git,
        &["config", "--local", "--get", "repo.syncstate.branch.default.merge"],
        cancel,
    )?;
    manifest_remote_ref_from_merge(&sync_merge)
}

/// Parses `git show-ref --head --dereference` output and reports
/// `(head_sha, head_not_remote)`.
#[cfg(test)]
pub fn parse_show_ref_head_remote(stdout: &str) -> (Option<String>, bool) {
    let (head_sha, head_not_remote, _, _) = parse_show_ref_head_remote_with_ref(stdout, None);
    (head_sha, head_not_remote)
}

/// Parses `git show-ref --head --dereference` output, preferring `manifest_ref`
/// (including its peeled `^{}` commit SHA when pointing to an annotated tag)
/// when present in the project, and otherwise falling back to `refs/remotes/*`
/// (or `refs/tags/*` only when no `refs/remotes/*` refs exist at all).
/// Returns `(head_sha, head_not_remote, used_manifest_ref, used_tags_fallback)`.
fn parse_show_ref_head_remote_with_ref(
    stdout: &str,
    manifest_ref: Option<&str>,
) -> (Option<String>, bool, bool, bool) {
    let mut head_sha: Option<String> = None;
    let mut manifest_sha: Option<&str> = None;
    let mut remote_shas: HashSet<&str> = HashSet::new();
    let mut tag_shas: HashSet<&str> = HashSet::new();
    for line in stdout.lines() {
        let Some((sha, refname)) = line.split_once(' ') else {
            continue;
        };
        if refname == "HEAD" {
            head_sha = Some(sha.to_owned());
        } else {
            // `git show-ref --dereference` emits `<tag-sha> <ref>` followed by
            // `<commit-sha> <ref>^{}`; let the peeled commit SHA overwrite.
            if manifest_ref
                .is_some_and(|m| refname == m || refname.strip_suffix("^{}") == Some(m))
            {
                manifest_sha = Some(sha);
            }
            if refname.starts_with("refs/remotes/") {
                remote_shas.insert(sha);
            } else if refname.starts_with("refs/tags/") {
                tag_shas.insert(sha);
            }
        }
    }
    if let Some(m_sha) = manifest_sha {
        let head_not_remote = head_sha.as_deref().is_some_and(|sha| sha != m_sha);
        (head_sha, head_not_remote, true, false)
    } else if !remote_shas.is_empty() {
        let head_not_remote = head_sha
            .as_deref()
            .is_some_and(|sha| !remote_shas.contains(sha));
        (head_sha, head_not_remote, false, false)
    } else {
        let head_not_remote = head_sha
            .as_deref()
            .is_some_and(|sha| !tag_shas.contains(sha));
        (head_sha, head_not_remote, false, !tag_shas.is_empty())
    }
}

fn local_branch_name(raw_ref: &str) -> Option<&str> {
    let branch = raw_ref.trim().strip_prefix("refs/heads/")?;
    (!branch.is_empty() && branch != ".invalid").then_some(branch)
}

/// Resolves the checked-out local branch name without running `git status`.
/// Reads `HEAD` directly on `files`-backend repos and falls back to
/// `git symbolic-ref -q HEAD` for `reftable` repos. Returns `None` if cancelled.
fn detect_current_branch(
    repo_top: &Path,
    rel_path: &Path,
    abs_path: &Path,
    cancel: &RepoCancelToken,
) -> Option<Option<String>> {
    if cancel.is_cancelled() {
        return None;
    }
    let git_dir = resolve_project_git_dir(&repo_top.join(".repo").join("projects"), repo_top, rel_path);
    let common_dir = resolve_common_git_dir(&git_dir);
    if !common_dir.join("reftable").is_dir() {
        if let Some(raw_head) = read_small_text_file(&git_dir.join("HEAD"), MAX_SMALL_REF_FILE_BYTES)
        {
            let head = raw_head.trim();
            if let Some(target) = head.strip_prefix("ref:") {
                if target.trim() != "refs/heads/.invalid" {
                    return Some(local_branch_name(target).map(str::to_owned));
                }
            }
            if is_git_oid(head) {
                return Some(None);
            }
        }
    }
    let mut cmd = git_command(abs_path);
    cmd.args(["symbolic-ref", "-q", "HEAD"]);
    match run_fast_cancellable_output(&mut cmd, cancel) {
        Ok(Some(out)) if out.status.success() => {
            let branch = String::from_utf8(out.stdout)
                .ok()
                .and_then(|s| local_branch_name(&s).map(str::to_owned));
            Some(branch)
        }
        Ok(None) => None,
        Ok(Some(_)) | Err(_) => Some(None),
    }
}

/// Counts commits reachable from `HEAD` ahead of `compare_ref` (or `--remotes`,
/// optionally including `--tags`). Returns `None` if cancelled.
fn count_local_commits(
    abs_path: &Path,
    compare_ref: Option<&str>,
    used_tags_fallback: bool,
    cancel: &RepoCancelToken,
) -> Option<usize> {
    let mut rev_list_cmd = git_command(abs_path);
    if let Some(mref) = compare_ref {
        rev_list_cmd.args(["rev-list", "--count", "HEAD", "--not", mref, "--"]);
    } else if used_tags_fallback {
        rev_list_cmd.args([
            "rev-list",
            "--count",
            "HEAD",
            "--not",
            "--remotes",
            "--tags",
            "--",
        ]);
    } else {
        rev_list_cmd.args(["rev-list", "--count", "HEAD", "--not", "--remotes", "--"]);
    }
    match run_fast_cancellable_output(&mut rev_list_cmd, cancel) {
        Ok(Some(out)) if out.status.success() => Some(
            String::from_utf8_lossy(&out.stdout)
                .trim()
                .parse::<usize>()
                .unwrap_or(0),
        ),
        Ok(None) => None,
        Ok(Some(_)) | Err(_) => Some(0),
    }
}

fn is_literal_full_ref(refname: &str) -> bool {
    refname.starts_with("refs/")
        && is_safe_relative_git_ref(refname)
        && !refname
            .bytes()
            .any(|b| matches!(b, b'^' | b'~' | b'@' | b'{' | b'}' | b'*' | b'?' | b'['))
}

/// Parses `git rev-parse HEAD^{commit} <mref>^{commit} --` stdout, returning
/// `Some(head_not_remote)` only when stdout holds two valid commit OIDs followed
/// by the `--` separator.
fn parse_rev_parse_head_manifest(stdout: &str) -> Option<bool> {
    let mut lines = stdout.lines();
    let head_sha = lines.next()?;
    let manifest_sha = lines.next()?;
    let sep = lines.next()?;
    if sep != "--" || lines.next().is_some() {
        return None;
    }
    if !is_git_oid(head_sha) || !is_git_oid(manifest_sha) {
        return None;
    }
    Some(!head_sha.eq_ignore_ascii_case(manifest_sha))
}

enum HeadManifestProbe {
    /// Both `HEAD` and `manifest_remote_ref` resolved to commits; holds `head_not_remote`.
    Resolved(bool),
    /// One or both refs were absent or did not peel to commits; fall back to `git show-ref`.
    Fallback,
    /// Scan cancellation was requested while probing.
    Cancelled,
}

/// Resolves `HEAD` and `manifest_remote_ref` directly as commits in a single
/// `git rev-parse` invocation so repositories with many refs/tags avoid dumping
/// every ref via `git show-ref`.
fn probe_head_and_manifest_commits(
    abs_path: &Path,
    manifest_remote_ref: &str,
    cancel: &RepoCancelToken,
) -> HeadManifestProbe {
    if !is_literal_full_ref(manifest_remote_ref) {
        return HeadManifestProbe::Fallback;
    }
    let manifest_spec = format!("{manifest_remote_ref}^{{commit}}");
    // Omit `--verify` because Git restricts `--verify` to a single revision;
    // append `--` so both arguments are parsed strictly as revisions rather than
    // working-tree paths, exiting non-zero when either cannot peel to a commit.
    let mut cmd = git_command(abs_path);
    cmd.args(["rev-parse", "HEAD^{commit}", &manifest_spec, "--"]);
    match run_fast_cancellable_output_capped(&mut cmd, Some(MAX_REV_PARSE_PROBE_BYTES), cancel) {
        Ok(Some(out)) if out.status.success() && !out.stdout_truncated => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            match parse_rev_parse_head_manifest(&stdout) {
                Some(head_not_remote) => HeadManifestProbe::Resolved(head_not_remote),
                None => HeadManifestProbe::Fallback,
            }
        }
        Ok(None) => HeadManifestProbe::Cancelled,
        Ok(Some(_)) | Err(_) => HeadManifestProbe::Fallback,
    }
}

/// Inspects one Git project inside `repo_top`, returning `None` if cancelled.
#[cfg(test)]
pub fn inspect_repo_project(
    repo_top: &Path,
    rel_path: &Path,
    cancel: &RepoCancelToken,
) -> Option<RepoProjectStatus> {
    inspect_repo_project_with_manifest_ref(repo_top, rel_path, None, &[], cancel, |_| {})
}

#[cfg(test)]
fn inspect_repo_project_with_manifest_ref(
    repo_top: &Path,
    rel_path: &Path,
    manifest_remote_ref: Option<&str>,
    nested_projects: &[PathBuf],
    cancel: &RepoCancelToken,
    on_partial: impl FnMut(RepoProjectStatus),
) -> Option<RepoProjectStatus> {
    inspect_repo_project_inner(
        repo_top,
        rel_path,
        manifest_remote_ref,
        nested_projects,
        None,
        cancel,
        on_partial,
    )
}

fn inspect_repo_project_inner(
    repo_top: &Path,
    rel_path: &Path,
    manifest_remote_ref: Option<&str>,
    nested_projects: &[PathBuf],
    prechecked_manifest_match: Option<bool>,
    cancel: &RepoCancelToken,
    mut on_partial: impl FnMut(RepoProjectStatus),
) -> Option<RepoProjectStatus> {
    if cancel.is_cancelled() {
        return None;
    }
    let abs_path = repo_top.join(rel_path);
    let make_error_status = |msg: String| RepoProjectStatus {
        rel_path: rel_path.to_path_buf(),
        abs_path: abs_path.clone(),
        branch: None,
        dirty_files: 0,
        head_not_remote: false,
        local_commits: 0,
        compare_ref: None,
        used_tags_fallback: false,
        error: Some(msg),
        scanned: true,
    };
    if !abs_path.is_dir() {
        return Some(make_error_status("Directory missing".into()));
    }

    // 1. Check whether HEAD matches the manifest remote ref (or any remote/tag ref).
    //    Reuse the `files`-backend OID match when available, then probe `HEAD` and
    //    `manifest_remote_ref` via `git rev-parse`, falling back to `git show-ref`
    //    only when neither resolves the comparison.
    let files_matched = match (manifest_remote_ref, prechecked_manifest_match) {
        (Some(_), Some(matched)) => matched,
        (Some(mref), None) => {
            let git_dir = resolve_project_git_dir(
                &repo_top.join(".repo").join("projects"),
                repo_top,
                rel_path,
            );
            let common_dir = resolve_common_git_dir(&git_dir);
            check_files_head(&git_dir, &common_dir, Some(mref)).matches_manifest
        }
        (None, _) => false,
    };
    let fast_result = if files_matched {
        Some((false, true, false))
    } else if let Some(mref) = manifest_remote_ref {
        match probe_head_and_manifest_commits(&abs_path, mref, cancel) {
            HeadManifestProbe::Resolved(head_not_remote) => Some((head_not_remote, true, false)),
            HeadManifestProbe::Fallback => None,
            HeadManifestProbe::Cancelled => return None,
        }
    } else {
        None
    };

    let (head_not_remote, used_manifest_ref, used_tags_fallback) = if let Some(res) = fast_result {
        res
    } else {
        let mut show_ref_cmd = git_command(&abs_path);
        show_ref_cmd.args(["show-ref", "--head", "--dereference"]);
        match run_fast_cancellable_output_capped(
            &mut show_ref_cmd,
            Some(MAX_SCAN_STDOUT_BYTES),
            cancel,
        ) {
            Ok(Some(out)) => {
                if out.status.success() {
                    if out.stdout_truncated {
                        return Some(make_error_status(format!(
                            "git show-ref output exceeded {} MiB limit",
                            MAX_SCAN_STDOUT_BYTES / (1024 * 1024)
                        )));
                    }
                    let stdout = String::from_utf8_lossy(&out.stdout);
                    let (_, not_remote, used_manifest, used_tags) =
                        parse_show_ref_head_remote_with_ref(&stdout, manifest_remote_ref);
                    (not_remote, used_manifest, used_tags)
                } else if out.status.code() == Some(1)
                    && out.stdout.is_empty()
                    && !out.stdout_truncated
                    && out.stderr.is_empty()
                {
                    // Newly initialized repository with no refs / unborn HEAD.
                    (false, false, false)
                } else {
                    let err = String::from_utf8_lossy(&out.stderr).trim().to_owned();
                    let msg = if err.is_empty() {
                        format!("git show-ref exited with {}", out.status)
                    } else {
                        err
                    };
                    return Some(make_error_status(msg));
                }
            }
            Ok(None) => return None,
            Err(err) => return Some(make_error_status(format!("git show-ref failed: {err}"))),
        }
    };

    // 2. When HEAD already differs from the manifest/remote ref, emit an early
    //    partial update with branch and ahead count before waiting on `git status`
    //    so diverged repositories (especially large ones) appear immediately.
    let compare_ref = if used_manifest_ref {
        manifest_remote_ref.map(str::to_owned)
    } else {
        None
    };
    let (local_commits, partial_branch) = if head_not_remote {
        let local_commits =
            count_local_commits(&abs_path, compare_ref.as_deref(), used_tags_fallback, cancel)?;
        let partial_branch = detect_current_branch(repo_top, rel_path, &abs_path, cancel)?;
        if cancel.is_cancelled() {
            return None;
        }
        on_partial(RepoProjectStatus {
            rel_path: rel_path.to_path_buf(),
            abs_path: abs_path.clone(),
            branch: partial_branch.clone(),
            dirty_files: 0,
            head_not_remote: true,
            local_commits,
            compare_ref: compare_ref.clone(),
            used_tags_fallback,
            error: None,
            scanned: false,
        });
        (local_commits, partial_branch)
    } else {
        (0, None)
    };

    // 3. Check working tree / index dirtiness and current branch in a single command.
    // - `core.checkStat=minimal` + `core.trustctime=false` compare `mtime` (seconds),
    //   `size`, and mode without re-hashing untouched prebuilt trees whose inode/ctime
    //   changed across clones or snapshots (since `GIT_OPTIONAL_LOCKS=0` prevents
    //   rewriting `.git/index`).
    // - `index.threads=2` bounds Git's internal preload-index pool so dozens of
    //   concurrent scans do not explode into hundreds of threads starving the UI.
    // - `--no-ahead-behind` skips expensive upstream rev-walks on stale tracking branches.
    let mut error: Option<String> = None;
    let mut status_cmd = git_command(&abs_path);
    status_cmd.args([
        "-c",
        "core.checkStat=minimal",
        "-c",
        "core.trustctime=false",
        "-c",
        "index.threads=2",
        "status",
        "--porcelain=v1",
        "-z",
        "--branch",
        "--no-ahead-behind",
        "--untracked-files=normal",
        "--ignore-submodules",
    ]);
    let (status_ok, status_branch, dirty_files) =
        match run_fast_cancellable_output(&mut status_cmd, cancel) {
            Ok(Some(out)) => {
                if out.status.success() {
                    let (branch, dirty) = parse_porcelain_z_status_in(
                        &out.stdout,
                        Some(&abs_path),
                        nested_projects,
                        cancel,
                    )?;
                    (true, branch, dirty)
                } else {
                    let err = String::from_utf8_lossy(&out.stderr).trim().to_owned();
                    error = Some(if err.is_empty() {
                        format!("git status exited with {}", out.status)
                    } else {
                        err
                    });
                    (false, None, 0)
                }
            }
            Ok(None) => return None,
            Err(err) => {
                error = Some(format!("git status failed: {err}"));
                (false, None, 0)
            }
        };
    let branch = if status_ok {
        status_branch
    } else {
        partial_branch
    };

    Some(RepoProjectStatus {
        rel_path: rel_path.to_path_buf(),
        abs_path,
        branch,
        dirty_files,
        head_not_remote,
        local_commits,
        compare_ref,
        used_tags_fallback,
        error,
        scanned: true,
    })
}

/// Returns `true` when every entry under `dir` (skipping `.git`, bounded by
/// depth and entry count) has `mtime < list_mtime`, failing safe (`false`) on
/// I/O errors, same-tick mtimes, or limits so callers fall back to `repo list -p`.
fn manifest_dir_is_strictly_older(
    dir: &Path,
    list_mtime: SystemTime,
    depth: usize,
    visited: &mut usize,
) -> bool {
    if depth > MAX_MANIFEST_WALK_DEPTH {
        return false;
    }
    let Ok(dir_meta) = fs::metadata(dir) else {
        return false;
    };
    let Ok(dir_mtime) = dir_meta.modified() else {
        return false;
    };
    if dir_mtime >= list_mtime {
        return false;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    for entry in entries {
        let Ok(entry) = entry else {
            return false;
        };
        if entry.file_name() == ".git" {
            continue;
        }
        *visited += 1;
        if *visited > MAX_MANIFEST_WALK_ENTRIES {
            return false;
        }
        let path = entry.path();
        let Ok(sym_meta) = fs::symlink_metadata(&path) else {
            return false;
        };
        let Ok(sym_mtime) = sym_meta.modified() else {
            return false;
        };
        if sym_mtime >= list_mtime {
            return false;
        }
        let Ok(meta) = fs::metadata(&path) else {
            return false;
        };
        let Ok(meta_mtime) = meta.modified() else {
            return false;
        };
        if meta_mtime >= list_mtime {
            return false;
        }
        if meta.is_dir() && !manifest_dir_is_strictly_older(&path, list_mtime, depth + 1, visited)
        {
            return false;
        }
    }
    true
}

/// Reads `.repo/project.list` directly on single-manifest checkouts when it is
/// strictly newer than all manifest XMLs, symlinks, local manifests, and
/// manifest git metadata, avoiding ~1-2s of Python startup in `repo list -p`.
/// Returns `None` to fall back to `repo list -p`.
fn try_read_project_list(repo_top: &Path) -> Option<Vec<PathBuf>> {
    let repo_dir = repo_top.join(".repo");
    if repo_dir.join("submanifests").exists() {
        return None;
    }
    let list_path = repo_dir.join("project.list");
    let list_meta = fs::metadata(&list_path).ok()?;
    if !list_meta.is_file() {
        return None;
    }
    let list_mtime = list_meta.modified().ok()?;

    // Require `manifest.xml` to exist and resolve (not be missing or a dangling
    // symlink), checking both symlink and target mtimes so `repo init -m`
    // invalidates the cache even when pointing to an older target.
    let manifest_xml = repo_dir.join("manifest.xml");
    let manifest_sym_meta = fs::symlink_metadata(&manifest_xml).ok()?;
    if manifest_sym_meta.modified().ok()? >= list_mtime {
        return None;
    }
    let manifest_target_meta = fs::metadata(&manifest_xml).ok()?;
    if manifest_target_meta.modified().ok()? >= list_mtime {
        return None;
    }
    for rel in [
        "local_manifest.xml",
        "manifests/.git/HEAD",
        "manifests/.git/index",
        "manifests.git/config",
        "manifests.git/HEAD",
        "manifests.git/index",
        "manifests.git/packed-refs",
    ] {
        if let Ok(meta) = fs::metadata(repo_dir.join(rel)) {
            if meta.modified().ok()? >= list_mtime {
                return None;
            }
        }
    }

    let mut visited = 0usize;
    for dir_rel in ["local_manifests", "manifests", "manifests.git/refs"] {
        let dir_path = repo_dir.join(dir_rel);
        if dir_path.is_dir()
            && !manifest_dir_is_strictly_older(&dir_path, list_mtime, 0, &mut visited)
        {
            return None;
        }
    }

    let raw = fs::read(&list_path).ok()?;
    let paths = parse_repo_list_bytes_strict(&raw)?;
    (!paths.is_empty()).then_some(paths)
}

fn is_safe_relative_git_ref(refname: &str) -> bool {
    if refname.is_empty()
        || refname.starts_with('/')
        || refname.ends_with('/')
        || refname.contains("..")
        || refname
            .bytes()
            .any(|b| b == 0 || b == b'\\' || b == b':' || b.is_ascii_control() || b.is_ascii_whitespace())
    {
        return false;
    }
    refname
        .split('/')
        .all(|comp| !comp.is_empty() && comp != "." && comp != "..")
        && Path::new(refname)
            .components()
            .all(|comp| matches!(comp, Component::Normal(_)))
}

fn is_git_oid(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn read_small_text_from_file(file: fs::File, max_bytes: u64) -> Option<String> {
    let mut buf = Vec::new();
    file.take(max_bytes + 1).read_to_end(&mut buf).ok()?;
    if buf.len() as u64 > max_bytes {
        return None;
    }
    String::from_utf8(buf).ok()
}

fn read_small_text_file(path: &Path, max_bytes: u64) -> Option<String> {
    read_small_text_from_file(fs::File::open(path).ok()?, max_bytes)
}

/// Streams `packed-refs` using a single file handle and bounded read budget so
/// parallel pre-scans do not buffer multi-megabyte `packed-refs` files in memory.
/// Prefers the peeled `^<oid>` target for annotated tags and stops early when
/// the file advertises `sorted` ordering past `refname`.
fn lookup_packed_ref(packed_path: &Path, refname: &str) -> Option<String> {
    let file = fs::File::open(packed_path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut reader = BufReader::new(file.take(MAX_PACKED_REFS_BYTES));
    let needle = refname.as_bytes();
    let mut line_buf = Vec::new();
    let mut found: Option<String> = None;
    let mut is_sorted = false;
    loop {
        line_buf.clear();
        let n = reader.read_until(b'\n', &mut line_buf).ok()?;
        if n == 0 {
            // If we stopped because the byte cap fell right on a newline after a
            // matched tag entry, a following `^<oid>` peeled line may be truncated.
            if found.is_some() && reader.get_ref().limit() == 0 {
                return None;
            }
            return found;
        }
        let ended_with_nl = line_buf.ends_with(b"\n");
        if !ended_with_nl && reader.get_ref().limit() == 0 {
            return None;
        }
        let line = line_buf
            .strip_suffix(b"\n")
            .unwrap_or(&line_buf);
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() {
            continue;
        }
        if line[0] == b'#' {
            if let Some(traits) = line.strip_prefix(b"# pack-refs with:") {
                is_sorted = traits.split(|&b| b == b' ').any(|tok| tok == b"sorted");
            }
            continue;
        }
        if line[0] == b'^' {
            if found.is_some() {
                let peeled = std::str::from_utf8(&line[1..]).ok()?.trim();
                return is_git_oid(peeled).then(|| peeled.to_owned());
            }
            continue;
        }
        if found.is_some() {
            return found;
        }
        if let Some(space) = line.iter().position(|&b| b == b' ') {
            let ref_bytes = &line[space + 1..];
            if ref_bytes == needle {
                let sha = std::str::from_utf8(&line[..space]).ok()?.trim();
                if is_git_oid(sha) {
                    found = Some(sha.to_owned());
                }
            } else if is_sorted && ref_bytes > needle {
                return None;
            }
        }
    }
}

/// Resolves a ref under `refs/` in a `files`-backend Git common directory by
/// following loose symbolic refs up to `MAX_SYMREF_DEPTH` and streaming
/// `packed-refs` on miss. Returns `None` if unresolved.
fn resolve_files_ref(common_dir: &Path, refname: &str, depth: u8) -> Option<String> {
    if depth > MAX_SYMREF_DEPTH
        || !refname.starts_with("refs/")
        || !is_safe_relative_git_ref(refname)
    {
        return None;
    }
    // Only fall through to `packed-refs` when the loose ref genuinely does not
    // exist; permission errors, oversized files, or invalid UTF-8 fail closed.
    match fs::File::open(common_dir.join(refname)) {
        Ok(file) => {
            let raw = read_small_text_from_file(file, MAX_SMALL_REF_FILE_BYTES)?;
            let val = raw.trim();
            if let Some(target) = val.strip_prefix("ref:") {
                return resolve_files_ref(common_dir, target.trim(), depth + 1);
            }
            is_git_oid(val).then(|| val.to_owned())
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            lookup_packed_ref(&common_dir.join("packed-refs"), refname)
        }
        Err(_) => None,
    }
}

/// Resolves the Git metadata directory for `rel`, checking `.repo/projects/<rel>.git`
/// first to avoid dereferencing working-tree symlinks, and falling back to
/// `<repo_top>/<rel>/.git` (including non-empty gitfile `gitdir:` indirection)
/// for plain checkouts and `--use-local-gitdirs` workspaces.
fn resolve_project_git_dir(projects_git_root: &Path, repo_top: &Path, rel: &Path) -> PathBuf {
    let mut repo_git_dir = projects_git_root.join(rel).into_os_string();
    repo_git_dir.push(".git");
    let repo_git_path = PathBuf::from(repo_git_dir);
    if repo_git_path.is_dir() {
        return repo_git_path;
    }
    let local_git = repo_top.join(rel).join(".git");
    if local_git.is_file() {
        if let Some(raw) = read_small_text_file(&local_git, MAX_SMALL_REF_FILE_BYTES) {
            if let Some(target) = raw.trim().strip_prefix("gitdir:").map(str::trim) {
                if !target.is_empty() {
                    let target_path = Path::new(target);
                    return if target_path.is_absolute() {
                        target_path.to_path_buf()
                    } else {
                        repo_top.join(rel).join(target_path)
                    };
                }
            }
        }
    }
    local_git
}

/// Resolves the shared Git common directory (`reftable/`, `refs/`, `packed-refs`)
/// for linked worktrees via `git_dir/commondir`, falling back to `git_dir`.
fn resolve_common_git_dir(git_dir: &Path) -> PathBuf {
    if let Some(raw) = read_small_text_file(&git_dir.join("commondir"), MAX_SMALL_REF_FILE_BYTES) {
        let target = raw.trim();
        if !target.is_empty() {
            let target_path = Path::new(target);
            return if target_path.is_absolute() {
                target_path.to_path_buf()
            } else {
                git_dir.join(target_path)
            };
        }
    }
    git_dir.to_path_buf()
}

fn detect_last_sync_mtime(repo_top: &Path) -> Option<SystemTime> {
    let repo_dir = repo_top.join(".repo");
    let mut latest = REPO_SYNC_MTIME_MARKERS
        .iter()
        .filter_map(|rel| fs::metadata(repo_dir.join(rel)).ok()?.modified().ok())
        .max();
    if let Some(mount_mt) = fs::metadata(repo_top.join(".abfs.mount-details"))
        .ok()
        .and_then(|m| m.modified().ok())
    {
        let cutoff = mount_mt.checked_add(ABFS_REMOUNT_GRACE).unwrap_or(mount_mt);
        latest = Some(latest.map_or(cutoff, |cur| cur.max(cutoff)));
    }
    latest
}

fn is_deprioritized_project(rel: &Path) -> bool {
    matches!(
        rel.components().next(),
        Some(Component::Normal(name)) if name.to_str().is_some_and(|s| DEPRIORITIZED_TOP_DIRS.contains(&s))
    )
}

/// Marks projects in `paths` matched by any entry in `frequently_modified_dirs`.
/// Matching works by path components in both directions:
/// - Forward: any project whose components start with the entry's components
///   (e.g. `"build"` matches `"build/soong"` and `"build/make"`, not `"buildables"`).
/// - Reverse: the deepest enclosing project whose components are a prefix of the
///   entry (e.g. `"frameworks/base/packages"` matches `"frameworks/base"` without
///   promoting an outer ancestor project when nested git projects exist).
fn compute_frequently_modified_flags(
    paths: &[PathBuf],
    frequently_modified_dirs: &[String],
) -> Vec<bool> {
    let mut flags = vec![false; paths.len()];
    let entries: Vec<Vec<&str>> = frequently_modified_dirs
        .iter()
        .filter_map(|raw| parse_frequently_modified_dir_components(raw))
        .collect();
    if entries.is_empty() || paths.is_empty() {
        return flags;
    }

    let project_comps: Vec<Vec<&OsStr>> = paths
        .iter()
        .map(|p| {
            p.components()
                .filter_map(|c| match c {
                    Component::Normal(name) => Some(name),
                    _ => None,
                })
                .collect()
        })
        .collect();

    for entry in &entries {
        let mut deepest_enclosing: Option<(usize, usize)> = None;
        for (idx, p_comps) in project_comps.iter().enumerate() {
            if p_comps.is_empty() {
                continue;
            }
            if p_comps.len() >= entry.len()
                && p_comps.iter().zip(entry.iter()).all(|(p, e)| *p == *e)
            {
                flags[idx] = true;
            }
            if entry.len() >= p_comps.len()
                && entry.iter().zip(p_comps.iter()).all(|(e, p)| *p == *e)
                && deepest_enclosing.is_none_or(|(_, best_len)| p_comps.len() > best_len)
            {
                deepest_enclosing = Some((idx, p_comps.len()));
            }
        }
        if let Some((idx, _)) = deepest_enclosing {
            flags[idx] = true;
        }
    }

    flags
}

/// Result of inspecting a project's `files`-backend `HEAD` against `manifest_remote_ref`.
struct FilesHeadCheck {
    /// `true` when `HEAD` is on a local branch or its resolved OID differs from
    /// `manifest_remote_ref`.
    likely_changed: bool,
    /// `true` only when `HEAD` and `manifest_remote_ref` both resolve to the
    /// exact same OID without spawning `git`.
    matches_manifest: bool,
}

fn check_files_head(
    git_dir: &Path,
    common_dir: &Path,
    manifest_remote_ref: Option<&str>,
) -> FilesHeadCheck {
    let default = FilesHeadCheck {
        likely_changed: false,
        matches_manifest: false,
    };
    if common_dir.join("reftable").is_dir() {
        return default;
    }
    let Some(raw_head) = read_small_text_file(&git_dir.join("HEAD"), MAX_SMALL_REF_FILE_BYTES)
    else {
        return default;
    };
    let head = raw_head.trim();
    let (on_local_branch, head_oid) = if let Some(target) = head.strip_prefix("ref:") {
        let target = target.trim();
        let on_branch = local_branch_name(target).is_some();
        let oid = on_branch
            .then(|| resolve_files_ref(common_dir, target, 0))
            .flatten();
        (on_branch, oid)
    } else if is_git_oid(head) {
        (false, Some(head.to_owned()))
    } else {
        (false, None)
    };
    let manifest_oid = match (head_oid.as_ref(), manifest_remote_ref) {
        (Some(_), Some(mref)) => resolve_files_ref(common_dir, mref, 0),
        _ => None,
    };
    let (matches_manifest, differs_from_manifest) =
        match (head_oid.as_deref(), manifest_oid.as_deref()) {
            (Some(h), Some(m)) => {
                let same = m.eq_ignore_ascii_case(h);
                (same, !same)
            }
            _ => (false, false),
        };
    FilesHeadCheck {
        likely_changed: on_local_branch || differs_from_manifest,
        matches_manifest,
    }
}

/// Checks lightweight Git-dir metadata (without spawning subprocesses) to decide
/// `(likely_changed, head_matches_manifest)`. Only `likely_changed` affects scan
/// priority; `head_matches_manifest` lets project inspection skip spawning `git`
/// for ref comparison when `files`-backend metadata already proves an exact match.
fn classify_project_for_scan(
    git_dir: &Path,
    index_mtime: Option<SystemTime>,
    manifest_remote_ref: Option<&str>,
    sync_mtime: Option<SystemTime>,
) -> (bool, bool) {
    if IN_PROGRESS_GIT_STATES
        .iter()
        .any(|marker| git_dir.join(marker).exists())
    {
        return (true, false);
    }
    // Detect backend per project using the common Git dir so mixed `files` /
    // `reftable` workspaces and linked worktrees (`commondir`) are handled accurately.
    let common_dir = resolve_common_git_dir(git_dir);
    if common_dir.join("reftable").is_dir() {
        if git_dir.join("COMMIT_EDITMSG").exists() {
            return (true, false);
        }
        // Check `index` rather than `reftable/tables.list` because background Git
        // maintenance compacts reftables without any local working-tree change.
        let index_newer = index_mtime
            .zip(sync_mtime)
            .is_some_and(|(idx_mt, sync_mt)| idx_mt > sync_mt);
        return (index_newer, false);
    }
    let head = check_files_head(git_dir, &common_dir, manifest_remote_ref);
    (head.likely_changed, head.matches_manifest)
}

struct ScanWorkPlan {
    order: Vec<usize>,
    /// Indexed by project position in `paths`; `true` when `files`-backend metadata
    /// already confirmed `HEAD` resolves to `manifest_remote_ref`.
    head_matches_manifest: Vec<bool>,
}

/// Orders project indices into priority tiers:
/// - Tier 0: user-configured frequently modified directories that are likely changed
/// - Tier 1: remaining user-configured frequently modified directories
/// - Tier 2: other likely-changed projects
/// - Tier 3: normal directories
/// - Tier 4: deprioritized directories
///
/// Within each tier, projects are sorted by `.git/index` byte size descending
/// (LPT) with alphabetical tie-breaking so prioritized and likely-changed repos
/// surface quickly without leaving large repos straggling at the tail of a tier.
/// UI rows remain keyed by alphabetical index. Returns `None` if cancelled
/// during the metadata pre-scan.
fn compute_scan_work_plan(
    repo_top: &Path,
    paths: &[PathBuf],
    manifest_remote_ref: Option<&str>,
    frequently_modified_dirs: &[String],
    cancel: &RepoCancelToken,
) -> Option<ScanWorkPlan> {
    if cancel.is_cancelled() {
        return None;
    }
    let projects_git_root = repo_top.join(".repo").join("projects");
    let sync_mtime = detect_last_sync_mtime(repo_top);
    let frequently_modified = compute_frequently_modified_flags(paths, frequently_modified_dirs);
    let mut ranked: Vec<(u8, u64, usize, bool)> = paths
        .par_iter()
        .enumerate()
        .map(|(idx, rel)| {
            if cancel.is_cancelled() {
                return (4, 0, idx, false);
            }
            let git_dir = resolve_project_git_dir(&projects_git_root, repo_top, rel);
            let index_meta = fs::metadata(git_dir.join("index")).ok();
            let index_size = index_meta.as_ref().map_or(0, fs::Metadata::len);
            let index_mtime = index_meta.and_then(|m| m.modified().ok());
            let (likely_changed, matches_manifest) = classify_project_for_scan(
                &git_dir,
                index_mtime,
                manifest_remote_ref,
                sync_mtime,
            );
            let tier = if frequently_modified[idx] {
                if likely_changed { 0 } else { 1 }
            } else if likely_changed {
                2
            } else if is_deprioritized_project(rel) {
                4
            } else {
                3
            };
            (tier, index_size, idx, matches_manifest)
        })
        .collect();
    if cancel.is_cancelled() {
        return None;
    }
    let mut head_matches_manifest = vec![false; paths.len()];
    for &(_, _, idx, matched) in &ranked {
        head_matches_manifest[idx] = matched;
    }
    ranked.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.cmp(&a.1)).then_with(|| a.2.cmp(&b.2)));
    let order = ranked.into_iter().map(|(_, _, idx, _)| idx).collect();
    Some(ScanWorkPlan {
        order,
        head_matches_manifest,
    })
}

#[cfg(test)]
fn compute_scan_work_order(
    repo_top: &Path,
    paths: &[PathBuf],
    manifest_remote_ref: Option<&str>,
    frequently_modified_dirs: &[String],
    cancel: &RepoCancelToken,
) -> Option<Vec<usize>> {
    compute_scan_work_plan(
        repo_top,
        paths,
        manifest_remote_ref,
        frequently_modified_dirs,
        cancel,
    )
    .map(|plan| plan.order)
}

/// Dynamically pops work items from `work_order` across `worker_threads`
/// parallel workers using a shared atomic cursor so highest-priority projects
/// at the head of `work_order` run concurrently from `t = 0` rather than being
/// serialized onto a single Rayon slice chunk.
fn dispatch_scan_work(
    work_order: &[usize],
    worker_threads: usize,
    cancel: &RepoCancelToken,
    scan_one: impl Fn(usize) + Sync,
) {
    let next = AtomicUsize::new(0);
    let workers = worker_threads.max(1).min(work_order.len().max(1));
    (0..workers).into_par_iter().for_each(|_| {
        while !cancel.is_cancelled() {
            let pos = next.fetch_add(1, Ordering::Relaxed);
            let Some(&idx) = work_order.get(pos) else {
                break;
            };
            scan_one(idx);
        }
    });
}

/// Spawns a cancellable background scan (reading `.repo/project.list` when fresh
/// or falling back to `repo list -p`), followed by a multi-threaded Rayon
/// inspection of every project's Git status and HEAD ref.
pub fn spawn_repo_scan(
    notifier: crate::RepaintNotifier,
    repo_top: PathBuf,
    frequently_modified_dirs: Vec<String>,
) -> RepoScanHandle {
    spawn_repo_scan_inner(
        notifier,
        repo_top,
        OsString::from("repo"),
        true,
        frequently_modified_dirs,
    )
}

#[cfg(test)]
pub(crate) fn spawn_repo_scan_with_bin(
    notifier: crate::RepaintNotifier,
    repo_top: PathBuf,
    repo_bin: OsString,
) -> RepoScanHandle {
    spawn_repo_scan_inner(notifier, repo_top, repo_bin, false, Vec::new())
}

fn spawn_repo_scan_inner(
    notifier: crate::RepaintNotifier,
    repo_top: PathBuf,
    repo_bin: OsString,
    allow_project_list_cache: bool,
    frequently_modified_dirs: Vec<String>,
) -> RepoScanHandle {
    let (tx, rx) = mpsc::channel();
    let cancel = Arc::new(RepoCancelToken::new());
    let cancel_worker = Arc::clone(&cancel);

    let spawn_res = thread::Builder::new()
        .name("contra-repo-scan".into())
        .spawn(move || {
            run_repo_scan_worker(
                notifier,
                repo_top,
                repo_bin,
                allow_project_list_cache,
                frequently_modified_dirs,
                tx,
                cancel_worker,
            );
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

fn run_group_cancellable_output(
    cmd: &mut Command,
    cancel: &RepoCancelToken,
) -> io::Result<Option<std::process::Output>> {
    if cancel.is_cancelled() {
        return Ok(None);
    }
    configure_isolated_process_group(cmd);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let Some(mut child) = spawn_with_etxtbsy_retry(cmd, cancel)? else {
        return Ok(None);
    };
    if !cancel.register_pid_with_mode(child.id(), true) {
        kill_process_group(child.id());
        cancel.terminate_and_clear(&mut child);
        return Ok(None);
    }
    let stderr_collector = child
        .stderr
        .take()
        .and_then(|stderr| spawn_stderr_collector(stderr, SUBPROCESS_STDERR_CAP));
    let mut stdout = Vec::new();
    if let Some(mut out) = child.stdout.take() {
        let mut chunk = [0u8; 8192];
        loop {
            match out.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => stdout.extend_from_slice(&chunk[..n]),
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => {
                    drop(out);
                    cancel.terminate_and_clear(&mut child);
                    let _ = finish_stderr(
                        stderr_collector,
                        SUBPROCESS_STDERR_CAP,
                        SUBPROCESS_STDERR_DRAIN_WAIT,
                    );
                    if cancel.is_cancelled() {
                        return Ok(None);
                    }
                    return Err(err);
                }
            }
            if cancel.is_cancelled() {
                break;
            }
        }
    }
    let Some(status) = cancel.wait_and_clear(&mut child)? else {
        let _ = finish_stderr(
            stderr_collector,
            SUBPROCESS_STDERR_CAP,
            SUBPROCESS_STDERR_DRAIN_WAIT,
        );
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

fn shared_repo_scan_pool() -> Option<&'static rayon::ThreadPool> {
    static POOL: OnceLock<Option<rayon::ThreadPool>> = OnceLock::new();
    POOL.get_or_init(|| {
        // Reserve CPU headroom for the UI thread, compositor, and software OpenGL
        // (`llvmpipe`), while bounding concurrent `git` workers across all tabs.
        let threads = thread::available_parallelism()
            .map_or(8, |n| (n.get() * 3 / 4).clamp(4, 48));
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|idx| format!("contra-repo-git-{idx}"))
            .build()
            .ok()
    })
    .as_ref()
}

fn list_repo_projects(
    repo_top: &Path,
    repo_bin: &OsString,
    allow_project_list_cache: bool,
    cancel: &RepoCancelToken,
) -> Result<Option<Vec<PathBuf>>, String> {
    if allow_project_list_cache {
        if let Some(paths) = try_read_project_list(repo_top) {
            return Ok(Some(paths));
        }
    }
    let mut list_cmd = Command::new(repo_bin);
    sanitize_git_env(&mut list_cmd);
    list_cmd.current_dir(repo_top).args(["list", "-p"]);

    let list_out = match run_group_cancellable_output(&mut list_cmd, cancel) {
        Ok(Some(out)) => out,
        Ok(None) => return Ok(None),
        Err(err) => {
            return Err(format!(
                "Failed to run `{} list -p`: {err}",
                repo_bin.to_string_lossy()
            ));
        }
    };
    if !list_out.status.success() {
        let stderr = String::from_utf8_lossy(&list_out.stderr).trim().to_owned();
        let detail = if stderr.is_empty() {
            format!("exit status {}", list_out.status)
        } else {
            stderr
        };
        return Err(format!(
            "`{} list -p` failed: {detail}",
            repo_bin.to_string_lossy()
        ));
    }
    Ok(Some(parse_repo_list_bytes(&list_out.stdout)))
}

struct BatchState {
    pending: Vec<(usize, RepoProjectStatus)>,
    has_visible_update: bool,
    sent_first_visible: bool,
    last_repaint: Instant,
    done: bool,
}

/// Sends all buffered updates on `tx` while the caller holds `batch_state`'s
/// lock so partial (`scanned == false`) and final (`scanned == true`) batches
/// are always delivered in lock order. Returns `true` when the UI should repaint.
fn flush_pending_batches_locked(
    guard: &mut BatchState,
    tx: &mpsc::Sender<RepoScanEvent>,
    now: Instant,
) -> bool {
    if guard.pending.is_empty() {
        return false;
    }
    if guard.has_visible_update {
        guard.sent_first_visible = true;
        guard.has_visible_update = false;
    }
    guard.last_repaint = now;
    let updates = std::mem::take(&mut guard.pending);
    tx.send(RepoScanEvent::Batch { updates }).is_ok()
}

fn run_repo_scan_worker(
    notifier: crate::RepaintNotifier,
    repo_top: PathBuf,
    repo_bin: OsString,
    allow_project_list_cache: bool,
    frequently_modified_dirs: Vec<String>,
    tx: mpsc::Sender<RepoScanEvent>,
    cancel: Arc<RepoCancelToken>,
) {
    let start = Instant::now();
    let paths = match list_repo_projects(&repo_top, &repo_bin, allow_project_list_cache, &cancel) {
        Ok(Some(paths)) => paths,
        Ok(None) => return,
        Err(err) => {
            let _ = tx.send(RepoScanEvent::Error(err));
            notifier.request_repaint();
            return;
        }
    };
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

    let manifest_remote_ref = detect_manifest_remote_ref(&repo_top, &cancel);
    if cancel.is_cancelled() {
        return;
    }

    let worker_threads = thread::available_parallelism()
        .map_or(8, |n| (n.get() * 3 / 4).clamp(4, 48))
        .min(paths.len().max(1));

    let batch_state = Mutex::new(BatchState {
        pending: Vec::with_capacity(INITIAL_BATCH_CAPACITY),
        has_visible_update: false,
        sent_first_visible: false,
        last_repaint: Instant::now(),
        done: false,
    });
    let batch_cv = Condvar::new();
    let push_status = |idx: usize, status: RepoProjectStatus| {
        if cancel.is_cancelled() {
            return;
        }
        let visible_update = status.is_changed() || status.error.is_some();
        // Repaint immediately on the very first changed/errored project so the main
        // panel populates without waiting, then cap all subsequent flushes/repaints
        // to `SCAN_FLUSH_INTERVAL` (~12 Hz) while waking the scoped timer thread so
        // buffered updates still flush even if all workers are busy in `git status`.
        let should_repaint = {
            let mut guard = batch_state.lock().unwrap_or_else(|e| e.into_inner());
            if cancel.is_cancelled() {
                false
            } else {
                let was_empty = guard.pending.is_empty();
                guard.pending.push((idx, status));
                guard.has_visible_update |= visible_update;
                let now = Instant::now();
                let first_visible_ready = !guard.sent_first_visible && guard.has_visible_update;
                if first_visible_ready
                    || now.duration_since(guard.last_repaint) >= SCAN_FLUSH_INTERVAL
                {
                    flush_pending_batches_locked(&mut guard, &tx, now)
                } else {
                    if was_empty {
                        batch_cv.notify_one();
                    }
                    false
                }
            }
        };
        if should_repaint {
            notifier.request_repaint();
        }
    };
    let scan_one = |idx: usize, head_matches_manifest: bool| {
        let parent = &paths[idx];
        let mut nested_children = Vec::new();
        for other in &paths[idx + 1..] {
            if let Ok(rel) = other.strip_prefix(parent) {
                if !rel.as_os_str().is_empty() {
                    nested_children.push(rel.to_path_buf());
                }
            } else {
                break;
            }
        }
        let Some(status) = inspect_repo_project_inner(
            &repo_top,
            parent,
            manifest_remote_ref.as_deref(),
            &nested_children,
            Some(head_matches_manifest),
            &cancel,
            |partial| push_status(idx, partial),
        ) else {
            return;
        };
        push_status(idx, status);
    };

    let run_scan = || {
        let Some(plan) = compute_scan_work_plan(
            &repo_top,
            &paths,
            manifest_remote_ref.as_deref(),
            &frequently_modified_dirs,
            &cancel,
        ) else {
            return;
        };
        dispatch_scan_work(&plan.order, worker_threads, &cancel, |idx| {
            scan_one(idx, plan.head_matches_manifest[idx]);
        });
    };
    struct FlushDoneGuard<'a>(&'a Mutex<BatchState>, &'a Condvar);
    impl Drop for FlushDoneGuard<'_> {
        fn drop(&mut self) {
            let mut guard = self.0.lock().unwrap_or_else(|e| e.into_inner());
            guard.done = true;
            self.1.notify_all();
        }
    }
    thread::scope(|scope| {
        let _flusher = thread::Builder::new()
            .name("contra-repo-flush".into())
            .spawn_scoped(scope, || loop {
                let should_repaint = {
                    let mut guard = batch_state.lock().unwrap_or_else(|e| e.into_inner());
                    loop {
                        if guard.done || cancel.is_cancelled() {
                            return;
                        }
                        if guard.pending.is_empty() {
                            guard = batch_cv.wait(guard).unwrap_or_else(|e| e.into_inner());
                            continue;
                        }
                        let elapsed = guard.last_repaint.elapsed();
                        if elapsed >= SCAN_FLUSH_INTERVAL {
                            break flush_pending_batches_locked(&mut guard, &tx, Instant::now());
                        }
                        let (next_guard, _) = batch_cv
                            .wait_timeout(guard, SCAN_FLUSH_INTERVAL - elapsed)
                            .unwrap_or_else(|e| e.into_inner());
                        guard = next_guard;
                    }
                };
                if should_repaint {
                    notifier.request_repaint();
                }
            });
        let _done_guard = FlushDoneGuard(&batch_state, &batch_cv);
        match shared_repo_scan_pool() {
            Some(pool) => pool.install(run_scan),
            None => run_scan(),
        }
    });

    if cancel.is_cancelled() {
        return;
    }
    let remaining = {
        let mut guard = batch_state.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut guard.pending)
    };
    if !remaining.is_empty() {
        let _ = tx.send(RepoScanEvent::Batch { updates: remaining });
    }
    let _ = tx.send(RepoScanEvent::Finished {
        elapsed_ms: start.elapsed().as_secs_f32() * 1000.0,
    });
    notifier.request_repaint();
}

/// Trims a trailing incomplete ANSI escape sequence so appending a reset/footer
/// after byte truncation never renders raw SGR parameters.
fn trim_incomplete_ansi_escape(text: &mut String) {
    let bytes = text.as_bytes();
    let Some(esc_pos) = bytes.iter().rposition(|&b| b == 0x1b) else {
        return;
    };
    let tail = &bytes[esc_pos + 1..];
    if tail.is_empty() {
        text.truncate(esc_pos);
        return;
    }
    if tail[0] == b'[' {
        let complete = tail[1..].iter().any(|&b| (0x40..=0x7e).contains(&b));
        if !complete {
            text.truncate(esc_pos);
        }
    }
}

/// Runs `cmd` while draining stderr concurrently (preventing pipe-buffer
/// deadlocks) and capturing up to `max_bytes` of stdout, terminating early if
/// stdout exceeds the cap or `cancel` is triggered.
fn run_command_bounded_stdout(
    cmd: &mut Command,
    max_bytes: usize,
    cancel: &RepoCancelToken,
) -> Result<(String, bool), String> {
    if cancel.is_cancelled() {
        return Err("Preview cancelled.".into());
    }
    // On Unix, isolate preview commands in their own session/process group so
    // cancellation or stdout-cap truncation terminates grandchildren inheriting
    // stdout/stderr.
    configure_isolated_process_group(cmd);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let Some(mut child) = spawn_with_etxtbsy_retry(cmd, cancel)
        .map_err(|err| format!("Failed to spawn process: {err}"))?
    else {
        return Err("Preview cancelled.".into());
    };
    if !cancel.register_pid_with_mode(child.id(), true) {
        kill_process_group(child.id());
        cancel.terminate_and_clear(&mut child);
        return Err("Preview cancelled.".into());
    }

    #[cfg(unix)]
    let (mut buf, err_buf, truncated, status) = {
        let drained = match drain_pipes_poll(
            child.stdout.take(),
            child.stderr.take(),
            StdoutLimit::StopOnOverflow(max_bytes),
            cancel,
        ) {
            Ok(Some(drained)) => drained,
            Ok(None) => {
                cancel.terminate_and_clear(&mut child);
                return Err("Preview cancelled.".into());
            }
            Err(err) => {
                cancel.terminate_and_clear(&mut child);
                if cancel.is_cancelled() {
                    return Err("Preview cancelled.".into());
                }
                return Err(format!("Failed reading command output: {err}"));
            }
        };
        let status = if drained.stdout_truncated {
            cancel.terminate_and_clear(&mut child);
            if cancel.is_cancelled() {
                return Err("Preview cancelled.".into());
            }
            None
        } else {
            let Some(status) = cancel
                .wait_and_clear(&mut child)
                .map_err(|err| format!("Failed waiting for command: {err}"))?
            else {
                return Err("Preview cancelled.".into());
            };
            Some(status)
        };
        (
            drained.stdout,
            drained.stderr,
            drained.stdout_truncated,
            status,
        )
    };

    #[cfg(not(unix))]
    let (mut buf, err_buf, truncated, status) = {
        let stderr_collector = child
            .stderr
            .take()
            .and_then(|stderr| spawn_stderr_collector(stderr, SUBPROCESS_STDERR_CAP));
        let (buf, truncated) = if let Some(mut stdout) = child.stdout.take() {
            match read_stdout_with_limit(
                &mut stdout,
                StdoutLimit::StopOnOverflow(max_bytes),
                cancel,
            ) {
                Ok(pair) => pair,
                Err(err) => {
                    drop(stdout);
                    cancel.terminate_and_clear(&mut child);
                    let _ = finish_stderr(
                        stderr_collector,
                        SUBPROCESS_STDERR_CAP,
                        SUBPROCESS_STDERR_DRAIN_WAIT,
                    );
                    if cancel.is_cancelled() {
                        return Err("Preview cancelled.".into());
                    }
                    return Err(format!("Failed reading command output: {err}"));
                }
            }
        } else {
            (Vec::new(), false)
        };
        if cancel.is_cancelled() {
            cancel.terminate_and_clear(&mut child);
            let _ = finish_stderr(
                stderr_collector,
                SUBPROCESS_STDERR_CAP,
                SUBPROCESS_STDERR_DRAIN_WAIT,
            );
            return Err("Preview cancelled.".into());
        }
        let status = if truncated {
            cancel.terminate_and_clear(&mut child);
            None
        } else {
            let Some(status) = cancel
                .wait_and_clear(&mut child)
                .map_err(|err| format!("Failed waiting for command: {err}"))?
            else {
                let _ = finish_stderr(
                    stderr_collector,
                    SUBPROCESS_STDERR_CAP,
                    SUBPROCESS_STDERR_DRAIN_WAIT,
                );
                return Err("Preview cancelled.".into());
            };
            Some(status)
        };
        let err_buf = finish_stderr(
            stderr_collector,
            SUBPROCESS_STDERR_CAP,
            SUBPROCESS_STDERR_DRAIN_WAIT,
        );
        (buf, err_buf, truncated, status)
    };

    if let Some(status) = status.filter(|s| !s.success()) {
        let err = String::from_utf8_lossy(&err_buf).trim().to_owned();
        return Err(if err.is_empty() {
            format!("git exited with {status}")
        } else {
            err
        });
    }
    if truncated {
        // Trim any trailing incomplete UTF-8 codepoint split at `max_bytes`.
        let mut len = buf.len();
        if len > 0 {
            let mut start = len - 1;
            let mut cont = 0usize;
            while cont < 3 && start > 0 && (buf[start] & 0b1100_0000) == 0b1000_0000 {
                start -= 1;
                cont += 1;
            }
            let first = buf[start];
            let expected = if first < 0x80 {
                1
            } else if (first & 0b1110_0000) == 0b1100_0000 {
                2
            } else if (first & 0b1111_0000) == 0b1110_0000 {
                3
            } else if (first & 0b1111_1000) == 0b1111_0000 {
                4
            } else {
                0
            };
            if expected > 0 && len - start < expected {
                len = start;
            }
        }
        buf.truncate(len);
    }
    let mut text = String::from_utf8_lossy(&buf).into_owned();
    if truncated {
        trim_incomplete_ansi_escape(&mut text);
    }
    Ok((text, truncated))
}

fn run_git_bounded_stdout(
    repo_root: &Path,
    args: &[&str],
    max_bytes: usize,
    cancel: &RepoCancelToken,
) -> Result<(String, bool), String> {
    let mut cmd = git_command(repo_root);
    cmd.args(args);
    run_command_bounded_stdout(&mut cmd, max_bytes, cancel)
}

fn append_status_preview_lines(out: &mut String, text: &str, truncated: bool) {
    let mut emitted_truncation = false;
    for (shown, line) in text.lines().enumerate() {
        if shown >= MAX_STATUS_PREVIEW_LINES {
            out.push_str("\x1b[0m\x1b[90m... (status truncated)\x1b[0m\n");
            emitted_truncation = true;
            break;
        }
        out.push_str(line);
        out.push('\n');
    }
    if truncated && !emitted_truncation {
        out.push_str("\x1b[0m\x1b[90m... (status truncated)\x1b[0m\n");
    }
}

fn build_repo_project_preview(
    project_path: &Path,
    head_not_remote: bool,
    local_commits: usize,
    compare_ref: Option<&str>,
    used_tags_fallback: bool,
    cancel: &RepoCancelToken,
) -> Option<String> {
    if cancel.is_cancelled() {
        return None;
    }
    if !project_path.is_dir() {
        return Some(format!(
            "Directory does not exist: {}",
            project_path.display()
        ));
    }

    let mut out = String::new();
    let status_res = run_git_bounded_stdout(
        project_path,
        &[
            "-c",
            "color.status=always",
            "-c",
            "core.checkStat=minimal",
            "-c",
            "core.trustctime=false",
            "-c",
            "index.threads=2",
            "status",
            "--short",
            "--branch",
            "--no-ahead-behind",
            "--untracked-files=normal",
            "--ignore-submodules",
        ],
        MAX_PREVIEW_BYTES / 2,
        cancel,
    );
    if cancel.is_cancelled() {
        return None;
    }
    match status_res {
        Ok((text, truncated)) => append_status_preview_lines(&mut out, &text, truncated),
        Err(err) => {
            out.push_str(&format!("\x1b[31mgit status error: {err}\x1b[0m\n"));
        }
    }

    if local_commits > 0 {
        let local_limit = MAX_LOCAL_COMMITS_PREVIEW.to_string();
        let mut local_args = vec![
            "log",
            "--color=always",
            "--no-show-signature",
            SHORT_HASH_ABBREV_ARG,
            LOG_PREVIEW_FORMAT,
            "-n",
            &local_limit,
            "HEAD",
            "--not",
        ];
        if let Some(mref) = compare_ref {
            local_args.push(mref);
        } else {
            local_args.push("--remotes");
            if used_tags_fallback {
                local_args.push("--tags");
            }
        }
        local_args.push("--");
        if let Ok((text, truncated)) =
            run_git_bounded_stdout(project_path, &local_args, MAX_PREVIEW_BYTES / 3, cancel)
        {
            let trimmed = text.trim_end();
            if !trimmed.is_empty() {
                out.push_str(&format!(
                    "\n\x1b[36mLocal commits ({local_commits}):\x1b[0m\n{trimmed}\n"
                ));
                if truncated || local_commits > MAX_LOCAL_COMMITS_PREVIEW {
                    out.push_str("\x1b[0m\x1b[90m... (more local commits)\x1b[0m\n");
                }
            }
        }
        if cancel.is_cancelled() {
            return None;
        }
    } else if head_not_remote {
        if let Some(mref) = compare_ref {
            out.push_str(&format!(
                "\n\x1b[33mHEAD differs from {mref} (0 commits ahead).\x1b[0m\n"
            ));
        } else if used_tags_fallback {
            out.push_str(
                "\n\x1b[33mHEAD does not match any tag ref (0 commits ahead of tags).\x1b[0m\n",
            );
        } else {
            out.push_str(
                "\n\x1b[33mHEAD does not match any remote ref (0 commits ahead of remotes).\x1b[0m\n",
            );
        }
    }

    let recent_limit = MAX_RECENT_COMMITS_PREVIEW.to_string();
    if let Ok((text, truncated)) = run_git_bounded_stdout(
        project_path,
        &[
            "log",
            "--color=always",
            "--no-show-signature",
            SHORT_HASH_ABBREV_ARG,
            LOG_PREVIEW_FORMAT,
            "-n",
            &recent_limit,
            "HEAD",
            "--",
        ],
        MAX_PREVIEW_BYTES / 3,
        cancel,
    ) {
        let trimmed = text.trim_end();
        if !trimmed.is_empty() {
            out.push_str(&format!("\n\x1b[36mRecent commits:\x1b[0m\n{trimmed}\n"));
            if truncated {
                out.push_str("\x1b[0m\x1b[90m... (truncated)\x1b[0m\n");
            }
        }
    }
    if cancel.is_cancelled() {
        return None;
    }

    Some(if out.is_empty() {
        "No preview available.".into()
    } else {
        out
    })
}

/// Handle for an in-flight Android repo project preview worker. Cancels any
/// active `git` subprocess automatically on drop.
pub struct RepoPreviewHandle {
    pub rx: Receiver<RepoPreviewResult>,
    cancel: Arc<RepoCancelToken>,
}

impl RepoPreviewHandle {
    #[cfg(test)]
    pub(crate) fn from_rx(rx: Receiver<RepoPreviewResult>) -> Self {
        Self {
            rx,
            cancel: Arc::new(RepoCancelToken::new()),
        }
    }
}

impl Drop for RepoPreviewHandle {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// Spawns a cancellable background worker to load an ANSI-colored status +
/// commit summary for the currently selected Android repo project.
pub fn spawn_repo_project_preview(
    notifier: crate::RepaintNotifier,
    generation: u64,
    project_path: PathBuf,
    head_not_remote: bool,
    local_commits: usize,
    compare_ref: Option<String>,
    used_tags_fallback: bool,
) -> RepoPreviewHandle {
    let (tx, rx) = mpsc::channel();
    let cancel = Arc::new(RepoCancelToken::new());
    let worker_tx = tx.clone();
    let worker_cancel = Arc::clone(&cancel);
    let worker_notifier = notifier.clone();
    if let Err(err) = thread::Builder::new()
        .name("contra-repo-preview".into())
        .spawn(move || {
            if let Some(text) = build_repo_project_preview(
                &project_path,
                head_not_remote,
                local_commits,
                compare_ref.as_deref(),
                used_tags_fallback,
                &worker_cancel,
            ) {
                let _ = worker_tx.send(RepoPreviewResult { generation, text });
                worker_notifier.request_repaint();
            }
        })
    {
        let _ = tx.send(RepoPreviewResult {
            generation,
            text: format!("Failed to start preview thread: {err}"),
        });
        notifier.request_repaint();
    }
    RepoPreviewHandle { rx, cancel }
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
        let cancel = RepoCancelToken::new();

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
    fn resolve_android_repo_top_prefers_explicit_then_env_then_cwd_fallback() {
        let tmp = tempfile::tempdir().unwrap();
        let ws_a = tmp.path().join("ws_a");
        let ws_b = tmp.path().join("ws_b");
        let sub_b = ws_b.join("frameworks/base");
        let plain = tmp.path().join("plain");
        fs::create_dir_all(ws_a.join(".repo")).unwrap();
        fs::create_dir_all(ws_b.join(".repo")).unwrap();
        fs::create_dir_all(&sub_b).unwrap();
        fs::create_dir_all(&plain).unwrap();

        let canon_a = normalize_canonical_path(ws_a.canonicalize().unwrap());
        let canon_b = normalize_canonical_path(ws_b.canonicalize().unwrap());

        // 1. Explicit `--repo-top` wins over both ANDROID_BUILD_TOP and cwd.
        assert_eq!(
            resolve_android_repo_top(Some(&sub_b), Some(ws_a.as_os_str()), Some(&ws_a)).unwrap(),
            canon_b
        );

        // 2. Without explicit `--repo-top`, ANDROID_BUILD_TOP takes precedence over cwd.
        assert_eq!(
            resolve_android_repo_top(None, Some(ws_a.as_os_str()), Some(&sub_b)).unwrap(),
            canon_a
        );

        // 3. Unset or empty ANDROID_BUILD_TOP falls back to walking up from cwd.
        assert_eq!(
            resolve_android_repo_top(None, None, Some(&sub_b)).unwrap(),
            canon_b
        );
        assert_eq!(
            resolve_android_repo_top(None, Some(OsStr::new("")), Some(&sub_b)).unwrap(),
            canon_b
        );

        // 4. Stale/non-repo ANDROID_BUILD_TOP falls back to valid cwd workspace.
        let missing = tmp.path().join("deleted_ws");
        assert_eq!(
            resolve_android_repo_top(None, Some(missing.as_os_str()), Some(&sub_b)).unwrap(),
            canon_b
        );

        // 5. Relative explicit `--repo-top` and relative `ANDROID_BUILD_TOP` resolve against `cwd`.
        assert_eq!(
            resolve_android_repo_top(Some(Path::new("ws_b/frameworks/base")), None, Some(tmp.path()))
                .unwrap(),
            canon_b
        );
        assert_eq!(
            resolve_android_repo_top(None, Some(OsStr::new("ws_a")), Some(tmp.path())).unwrap(),
            canon_a
        );
        // Empty explicit path is rejected rather than collapsing to `cwd`.
        assert!(resolve_android_repo_top(Some(Path::new("")), None, Some(&ws_a)).is_err());

        // 6. Both invalid returns a clear error mentioning ANDROID_BUILD_TOP and cwd.
        let err = resolve_android_repo_top(None, Some(missing.as_os_str()), Some(&plain))
            .unwrap_err();
        assert!(err.contains("ANDROID_BUILD_TOP"), "unexpected error: {err}");
        assert!(err.contains("fallback from cwd"), "unexpected error: {err}");
    }

    #[test]
    fn inspect_repo_project_handles_unborn_no_remotes_head_file_and_deref_tags() {
        let tmp = tempfile::tempdir().unwrap();
        let cancel = RepoCancelToken::new();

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
        let preview = build_repo_project_preview(
            &proj,
            true,
            0,
            None,
            false,
            &RepoCancelToken::new(),
        )
        .unwrap();
        assert!(preview.contains("HEAD does not match any remote ref"));
        assert!(preview.contains("\x1b[36mRecent commits:\x1b[0m"));

        // Draining >64 KiB of stderr while reading stdout completes without deadlocking,
        // and stdout exceeding `max_bytes` truncates cleanly.
        #[cfg(unix)]
        {
            let cancel = RepoCancelToken::new();
            let mut big_stderr = Command::new("/bin/sh");
            big_stderr.args([
                "-c",
                "dd if=/dev/zero bs=1024 count=96 2>/dev/null | tr '\\0' 'e' >&2; echo ok_stdout",
            ]);
            let (out, truncated) =
                run_command_bounded_stdout(&mut big_stderr, 1024, &cancel).unwrap();
            assert!(!truncated);
            assert_eq!(out.trim(), "ok_stdout");

            let mut big_stdout = Command::new("/bin/sh");
            big_stdout.args([
                "-c",
                "dd if=/dev/zero bs=1024 count=32 2>/dev/null | tr '\\0' 'a'",
            ]);
            let (out, truncated) =
                run_command_bounded_stdout(&mut big_stdout, 512, &cancel).unwrap();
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
            RepoScanEvent::Error(msg) => assert!(msg.contains("manifest broken"), "got: {msg}"),
            other => panic!("expected RepoScanEvent::Error, got {other:?}"),
        }

        // 2. Empty `repo list -p` emits empty `ProjectsListed` followed by `Finished`.
        let empty_bin = make_script("empty-repo", "#!/bin/sh\nexit 0\n");
        let handle = spawn_repo_scan_with_bin(crate::RepaintNotifier::new(), top.clone(), empty_bin);
        match handle.rx.recv_timeout(Duration::from_secs(5)).unwrap() {
            RepoScanEvent::ProjectsListed { paths } => assert!(paths.is_empty()),
            other => panic!("expected empty ProjectsListed, got {other:?}"),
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

    #[test]
    fn project_list_cache_and_lpt_work_order_work_with_manifest_freshness() {
        let tmp = tempfile::tempdir().unwrap();
        let top = tmp.path().join("ws");
        let repo_dir = top.join(".repo");
        fs::create_dir_all(repo_dir.join("manifests")).unwrap();
        fs::create_dir_all(repo_dir.join("local_manifests")).unwrap();
        fs::create_dir_all(repo_dir.join("manifests.git")).unwrap();

        // Missing `.repo/project.list` -> returns None (fallback to `repo list -p`).
        assert!(try_read_project_list(&top).is_none());

        // Populate manifest files first, then wait briefly so `.repo/project.list`
        // has a strictly newer mtime across filesystems with coarse timestamps.
        fs::write(repo_dir.join("manifests/default.xml"), "<manifest/>\n").unwrap();
        fs::write(repo_dir.join("manifests/other.xml"), "<manifest/>\n").unwrap();
        fs::write(repo_dir.join("local_manifests/extra.xml"), "<manifest/>\n").unwrap();
        fs::write(repo_dir.join("manifests.git/config"), "[core]\n").unwrap();
        fs::write(repo_dir.join("manifest.xml"), "<manifest><include name=\"default.xml\"/></manifest>\n").unwrap();

        let write_fresh_project_list = || {
            thread::sleep(Duration::from_millis(20));
            fs::write(repo_dir.join("project.list"), "cts\nart\nframeworks/base\n").unwrap();
        };
        write_fresh_project_list();
        let expected = Some(vec![
            PathBuf::from("art"),
            PathBuf::from("cts"),
            PathBuf::from("frameworks/base"),
        ]);
        assert_eq!(try_read_project_list(&top), expected);

        // 1. In-place edit to `.repo/local_manifests/extra.xml` invalidates cache.
        thread::sleep(Duration::from_millis(20));
        fs::write(repo_dir.join("local_manifests/extra.xml"), "<manifest><project/></manifest>\n")
            .unwrap();
        assert!(try_read_project_list(&top).is_none());
        write_fresh_project_list();
        assert_eq!(try_read_project_list(&top), expected);

        // 2. Legacy `.repo/local_manifest.xml` newer than project.list invalidates cache.
        thread::sleep(Duration::from_millis(20));
        fs::write(repo_dir.join("local_manifest.xml"), "<manifest/>\n").unwrap();
        assert!(try_read_project_list(&top).is_none());
        fs::remove_file(repo_dir.join("local_manifest.xml")).unwrap();
        write_fresh_project_list();

        // 3. Editing `.repo/manifests/default.xml` (included via wrapper manifest.xml) invalidates cache.
        thread::sleep(Duration::from_millis(20));
        fs::write(repo_dir.join("manifests/default.xml"), "<manifest><!-- edit --></manifest>\n")
            .unwrap();
        assert!(try_read_project_list(&top).is_none());
        write_fresh_project_list();

        // 4. Updating `.repo/manifests.git/config` (`repo init -g/-m`) invalidates cache.
        thread::sleep(Duration::from_millis(20));
        fs::write(repo_dir.join("manifests.git/config"), "[manifest]\ngroups = all\n").unwrap();
        assert!(try_read_project_list(&top).is_none());
        write_fresh_project_list();

        // 5. Re-pointing a symlinked `manifest.xml` to an older XML target invalidates cache
        // via `symlink_metadata`.
        #[cfg(unix)]
        {
            fs::remove_file(repo_dir.join("manifest.xml")).unwrap();
            std::os::unix::fs::symlink(
                repo_dir.join("manifests/default.xml"),
                repo_dir.join("manifest.xml"),
            )
            .unwrap();
            write_fresh_project_list();
            assert_eq!(try_read_project_list(&top), expected);

            thread::sleep(Duration::from_millis(20));
            fs::remove_file(repo_dir.join("manifest.xml")).unwrap();
            std::os::unix::fs::symlink(
                repo_dir.join("manifests/other.xml"),
                repo_dir.join("manifest.xml"),
            )
            .unwrap();
            assert!(try_read_project_list(&top).is_none());
            write_fresh_project_list();
        }

        // 6. Multi-manifest checkout (`submanifests` present) falls back to `repo list -p`.
        fs::create_dir_all(repo_dir.join("submanifests")).unwrap();
        assert!(try_read_project_list(&top).is_none());
        fs::remove_dir_all(repo_dir.join("submanifests")).unwrap();

        // LPT ordering places projects with larger `.git/index` first while preserving
        // alphabetical tie-breaking, and dynamic cursor dispatch starts all workers on
        // the head items concurrently (proven by a 2-thread barrier on the top 2 items).
        let paths = vec![
            PathBuf::from("art"),
            PathBuf::from("cts"),
            PathBuf::from("frameworks/base"),
            PathBuf::from("packages/apps"),
        ];
        for p in &paths {
            fs::create_dir_all(top.join(p).join(".git")).unwrap();
        }
        fs::write(top.join("art/.git/index"), vec![0u8; 100]).unwrap();
        fs::write(top.join("cts/.git/index"), vec![0u8; 100]).unwrap();
        fs::write(top.join("frameworks/base/.git/index"), vec![0u8; 5000]).unwrap();
        fs::write(top.join("packages/apps/.git/index"), vec![0u8; 4000]).unwrap();
        let cancel = RepoCancelToken::new();
        let order = compute_scan_work_order(&top, &paths, None, &[], &cancel).unwrap();
        assert_eq!(order, vec![2, 3, 0, 1]);

        let barrier = std::sync::Barrier::new(2);
        let dispatched = Mutex::new(Vec::new());
        let pool = rayon::ThreadPoolBuilder::new().num_threads(2).build().unwrap();
        pool.install(|| {
            dispatch_scan_work(&order, 2, &cancel, |idx| {
                if idx == 2 || idx == 3 {
                    barrier.wait();
                }
                dispatched.lock().unwrap().push(idx);
            });
        });
        let mut seen = dispatched.into_inner().unwrap();
        seen.sort();
        assert_eq!(seen, vec![0, 1, 2, 3]);
    }

    #[cfg(unix)]
    #[test]
    fn fast_cancellable_output_drains_large_stdout_and_stderr_and_cancels_promptly() {
        let cancel = RepoCancelToken::new();
        // Simultaneous >64 KiB stdout AND >64 KiB stderr must complete without deadlock.
        let mut cmd = Command::new("/bin/sh");
        cmd.args([
            "-c",
            "dd if=/dev/zero bs=1024 count=96 2>/dev/null | tr '\\0' 'e' >&2 & \
             dd if=/dev/zero bs=1024 count=96 2>/dev/null | tr '\\0' 'o'; wait",
        ]);
        let out = run_fast_cancellable_output(&mut cmd, &cancel)
            .unwrap()
            .expect("not cancelled");
        assert!(out.status.success());
        assert_eq!(out.stdout.len(), 96 * 1024);
        assert_eq!(out.stderr.len(), SUBPROCESS_STDERR_CAP);

        // Cancelling a silent sleeping child returns `Ok(None)` promptly.
        let sleep_cancel = Arc::new(RepoCancelToken::new());
        let cancel_clone = Arc::clone(&sleep_cancel);
        let killer = thread::spawn(move || {
            thread::sleep(Duration::from_millis(80));
            cancel_clone.cancel();
        });
        let mut sleep_cmd = Command::new("/bin/sh");
        sleep_cmd.args(["-c", "exec sleep 30"]);
        let start = Instant::now();
        let res = run_fast_cancellable_output(&mut sleep_cmd, &sleep_cancel).unwrap();
        killer.join().unwrap();
        assert!(res.is_none());
        assert!(start.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn show_ref_dereferences_annotated_manifest_tags_and_validates_project_list_paths() {
        // Annotated tag pointed to by `refs/remotes/m/main` emits `<tag> ref` followed by `<commit> ref^{}`.
        let annotated = "\
1111111111111111111111111111111111111111 HEAD
2222222222222222222222222222222222222222 refs/remotes/m/main
1111111111111111111111111111111111111111 refs/remotes/m/main^{}
";
        let (_, head_not_remote, used_manifest, _) =
            parse_show_ref_head_remote_with_ref(annotated, Some("refs/remotes/m/main"));
        assert!(used_manifest);
        assert!(
            !head_not_remote,
            "HEAD matching peeled annotated tag refs/remotes/m/main^{{}} must be clean"
        );

        // When `refs/remotes/*` exists (without manifest ref), local tags must not hide a diverged HEAD.
        let with_remotes_and_tag = "\
aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa HEAD
bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb refs/remotes/aosp/main
aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa refs/tags/local-checkpoint
";
        let (_, head_not_remote, used_manifest, used_tags) =
            parse_show_ref_head_remote_with_ref(with_remotes_and_tag, None);
        assert!(!used_manifest);
        assert!(!used_tags);
        assert!(head_not_remote);

        // Path validation rejects traversal, absolute paths, `.repo`, and NUL bytes; skips blank/whitespace lines.
        assert_eq!(
            parse_repo_list_bytes_strict(b"art\n   \n\t\r\nframeworks/base\n"),
            Some(vec![PathBuf::from("art"), PathBuf::from("frameworks/base")])
        );
        assert_eq!(parse_repo_list_bytes_strict(b"../escape\n"), None);
        assert_eq!(parse_repo_list_bytes_strict(b"/abs/repo\n"), None);
        assert_eq!(parse_repo_list_bytes_strict(b".repo/manifests\n"), None);
        assert_eq!(parse_repo_list_bytes_strict(b"foo\0bar\n"), None);
    }

    #[test]
    fn detect_manifest_remote_ref_supports_default_abfs_branch_and_syncstate() {
        let cancel = RepoCancelToken::new();
        let tmp = tempfile::tempdir().unwrap();
        let top = tmp.path().join("ws");
        let mg = top.join(".repo/manifests.git");
        fs::create_dir_all(&mg).unwrap();
        let run_mg = |args: &[&str]| {
            let out = Command::new("git")
                .env("LC_ALL", "C")
                .arg("--git-dir")
                .arg(&mg)
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git --git-dir {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run_git(&mg, &["init", "--bare", "-q", "-b", "main"]);

        // 1. Standard repo: `branch.default.merge` wins.
        run_mg(&["config", "branch.default.merge", "refs/heads/main-without-vendor"]);
        assert_eq!(
            detect_manifest_remote_ref(&top, &cancel).as_deref(),
            Some("refs/remotes/m/main-without-vendor")
        );

        // 2. ABFS layout: no `[branch "default"]`, uses symbolic HEAD's branch section.
        run_mg(&["config", "--unset", "branch.default.merge"]);
        run_mg(&["config", "branch.main.merge", "refs/heads/main"]);
        assert_eq!(
            detect_manifest_remote_ref(&top, &cancel).as_deref(),
            Some("refs/remotes/m/main")
        );

        // 3. Missing branch config falls back to `repo.syncstate.branch.default.merge`.
        run_mg(&["config", "--unset", "branch.main.merge"]);
        run_mg(&["config", "repo.syncstate.branch.default.merge", "refs/heads/release"]);
        assert_eq!(
            detect_manifest_remote_ref(&top, &cancel).as_deref(),
            Some("refs/remotes/m/release")
        );

        // 4. Non-branch symbolic HEAD does not look up `branch.<short>.merge`.
        run_mg(&["config", "--unset", "repo.syncstate.branch.default.merge"]);
        run_mg(&["config", "branch.v1.merge", "refs/heads/wrong"]);
        run_mg(&["symbolic-ref", "HEAD", "refs/tags/v1"]);
        assert_eq!(detect_manifest_remote_ref(&top, &cancel), None);

        // 5. Rejects traversal segments, embedded `..`, and whitespace in configured merge ref.
        for bad in ["refs/heads/../escape", "refs/heads/foo..bar", "refs/heads/has space"] {
            run_mg(&["config", "branch.default.merge", bad]);
            assert_eq!(detect_manifest_remote_ref(&top, &cancel), None, "bad={bad}");
        }
    }

    fn write_file_with_mtime(path: &Path, bytes: &[u8], mtime: SystemTime) {
        let mut file = fs::File::create(path).unwrap();
        io::Write::write_all(&mut file, bytes).unwrap();
        file.set_modified(mtime).unwrap();
    }

    #[test]
    fn compute_scan_work_order_prioritizes_three_tiers_with_lpt_within_tiers() {
        let tmp = tempfile::tempdir().unwrap();
        let top = tmp.path().join("ws");
        let repo_projects = top.join(".repo/projects");
        fs::create_dir_all(&repo_projects).unwrap();
        let mref = "refs/remotes/m/main";
        let synced_oid = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let other_oid = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let base_time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let sync_time = base_time + Duration::from_secs(10);

        let make_files_git = |rel: &str, head: &str, idx_bytes: usize| {
            let gd = repo_projects.join(format!("{rel}.git"));
            fs::create_dir_all(gd.join("refs/remotes/m")).unwrap();
            fs::write(gd.join("HEAD"), format!("{head}\n")).unwrap();
            write_file_with_mtime(&gd.join("index"), &vec![0u8; idx_bytes], base_time);
            gd
        };

        // Tier 1 (normal), synced via symbolic ref -> sorted packed-refs.
        let art = make_files_git("art", synced_oid, 5_000);
        fs::write(art.join(mref), "ref: refs/remotes/goog/main\n").unwrap();
        fs::write(
            art.join("packed-refs"),
            format!(
                "# pack-refs with: peeled fully-peeled sorted \n\
                 {synced_oid} refs/remotes/goog/main\n\
                 {other_oid} refs/tags/z-later\n"
            ),
        )
        .unwrap();

        // Synced via annotated tag peeled line in packed-refs -> stays Tier 1.
        let bionic = make_files_git("bionic", synced_oid, 1_000);
        fs::write(bionic.join(mref), "ref: refs/tags/v1\n").unwrap();
        fs::write(
            bionic.join("packed-refs"),
            format!("1111111111111111111111111111111111111111 refs/tags/v1\n^{synced_oid}\n"),
        )
        .unwrap();

        // Non-deprioritized directory whose name merely starts with `external`.
        let ext_extra = make_files_git("external_extra", synced_oid, 2_000);
        fs::write(ext_extra.join(mref), format!("{synced_oid}\n")).unwrap();

        // Tier 2 (deprioritized): huge `external/big` and exact `development` repo.
        let ext_big = make_files_git("external/big", synced_oid, 90_000);
        fs::write(ext_big.join(mref), format!("{synced_oid}\n")).unwrap();
        let dev = make_files_git("development", synced_oid, 10_000);
        fs::write(dev.join(mref), format!("{synced_oid}\n")).unwrap();

        // Tier 0 (`files` on local branch, small index) beats huge Tier 1/2 repos.
        make_files_git("packages/small_branch", "ref: refs/heads/topic", 50);

        // Tier 0 (`files` detached HEAD differing from manifest ref, via local `.git` dir).
        let local_git = top.join("frameworks/base/.git");
        fs::create_dir_all(local_git.join("refs/remotes/m")).unwrap();
        fs::write(local_git.join("HEAD"), format!("{other_oid}\n")).unwrap();
        fs::write(local_git.join(mref), format!("{synced_oid}\n")).unwrap();
        write_file_with_mtime(&local_git.join("index"), &vec![0u8; 500], base_time);

        // Tier 0 (`reftable` with COMMIT_EDITMSG) vs clean `reftable` (Tier 1).
        let rt_dirty = repo_projects.join("system/rt_dirty.git");
        fs::create_dir_all(rt_dirty.join("reftable")).unwrap();
        fs::write(rt_dirty.join("HEAD"), "ref: refs/heads/.invalid\n").unwrap();
        fs::write(rt_dirty.join("COMMIT_EDITMSG"), "wip\n").unwrap();
        write_file_with_mtime(&rt_dirty.join("index"), &[0u8; 200], base_time);

        let rt_clean = repo_projects.join("system/rt_clean.git");
        fs::create_dir_all(rt_clean.join("reftable")).unwrap();
        fs::write(rt_clean.join("HEAD"), "ref: refs/heads/.invalid\n").unwrap();
        write_file_with_mtime(&rt_clean.join("index"), &vec![0u8; 3_000], base_time);

        // Tier 0 (`reftable` whose `index` is newer than sync marker).
        let rt_staged = repo_projects.join("system/rt_staged.git");
        fs::create_dir_all(rt_staged.join("reftable")).unwrap();
        fs::write(rt_staged.join("HEAD"), "ref: refs/heads/.invalid\n").unwrap();

        // Symref loop must fail safe (no infinite recursion, stays Tier 1).
        let looped = make_files_git("tools/looped", synced_oid, 500);
        fs::write(looped.join(mref), "ref: refs/remotes/m/other\n").unwrap();
        fs::write(looped.join("refs/remotes/m/other"), "ref: refs/remotes/m/main\n").unwrap();

        write_file_with_mtime(&top.join(".repo/project.list"), b"placeholder\n", sync_time);
        // Touching `reftable/tables.list` after sync must NOT promote `rt_clean`.
        write_file_with_mtime(
            &rt_clean.join("reftable/tables.list"),
            b"0x01.ref\n",
            sync_time + Duration::from_secs(10),
        );
        // Updating `index` after sync MUST promote `rt_staged`.
        write_file_with_mtime(
            &rt_staged.join("index"),
            &[0u8; 100],
            sync_time + Duration::from_secs(10),
        );

        let mut paths: Vec<PathBuf> = [
            "art",
            "bionic",
            "development",
            "external/big",
            "external_extra",
            "frameworks/base",
            "packages/small_branch",
            "system/rt_clean",
            "system/rt_dirty",
            "system/rt_staged",
            "tools/looped",
        ]
        .into_iter()
        .map(PathBuf::from)
        .collect();
        paths.sort();

        let cancel = RepoCancelToken::new();
        let ordered = || -> Vec<&str> {
            compute_scan_work_order(&top, &paths, Some(mref), &[], &cancel)
                .unwrap()
                .into_iter()
                .map(|i| paths[i].to_str().unwrap())
                .collect()
        };
        assert_eq!(
            ordered(),
            vec![
                // Tier 0 (LPT): 500, 200, 100, 50
                "frameworks/base",
                "system/rt_dirty",
                "system/rt_staged",
                "packages/small_branch",
                // Tier 1 (LPT): 5000, 3000, 2000, 1000, 500
                "art",
                "system/rt_clean",
                "external_extra",
                "bionic",
                "tools/looped",
                // Tier 2 (LPT): 90000, 10000
                "external/big",
                "development",
            ]
        );

        // ABFS grace window: `mount_mt < idx_mt <= mount_mt + ABFS_REMOUNT_GRACE`
        // suppresses `rt_staged`, while `idx_mt > mount_mt + ABFS_REMOUNT_GRACE`
        // promotes it back to Tier 0.
        let mount_time = sync_time + Duration::from_secs(5);
        write_file_with_mtime(&top.join(".abfs.mount-details"), b"{}\n", mount_time);
        let inside_grace = ordered();
        assert_eq!(
            &inside_grace[..3],
            &["frameworks/base", "system/rt_dirty", "packages/small_branch"]
        );
        assert_eq!(inside_grace[8], "system/rt_staged");

        write_file_with_mtime(
            &rt_staged.join("index"),
            &[0u8; 100],
            mount_time + ABFS_REMOUNT_GRACE + Duration::from_secs(1),
        );
        assert_eq!(ordered()[2], "system/rt_staged");
    }

    #[test]
    fn work_order_metadata_guards_refs_gitfile_commondir_state_and_cancel() {
        let tmp = tempfile::tempdir().unwrap();
        let top = tmp.path().join("ws");
        fs::create_dir_all(top.join(".repo")).unwrap();

        // Reject unprefixed refs, drive-letter prefixes, and embedded `..`.
        assert!(!is_safe_relative_git_ref("D:/refs/heads/main"));
        assert!(!is_safe_relative_git_ref("refs/heads/a..b"));
        let sample_gd = tmp.path().join("sample.git");
        fs::create_dir_all(&sample_gd).unwrap();
        fs::write(sample_gd.join("config"), "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n").unwrap();
        assert_eq!(resolve_files_ref(&sample_gd, "config", 0), None);

        // Linked worktree via `gitdir:` + `commondir` detects `reftable` and `COMMIT_EDITMSG`.
        let common = tmp.path().join("shared.git");
        let wt_git = common.join("worktrees/wt1");
        fs::create_dir_all(common.join("reftable")).unwrap();
        fs::create_dir_all(&wt_git).unwrap();
        fs::write(wt_git.join("commondir"), "../..\n").unwrap();
        fs::write(wt_git.join("HEAD"), "ref: refs/heads/.invalid\n").unwrap();
        fs::write(wt_git.join("COMMIT_EDITMSG"), "worktree edit\n").unwrap();
        let wt_dir = top.join("wt_proj");
        fs::create_dir_all(&wt_dir).unwrap();
        fs::write(wt_dir.join(".git"), format!("gitdir: {}\n", wt_git.display())).unwrap();

        // Empty `gitdir:` must NOT inspect working-tree `HEAD` or `MERGE_HEAD`.
        let empty_wt = top.join("empty_gitdir");
        fs::create_dir_all(&empty_wt).unwrap();
        fs::write(empty_wt.join(".git"), "gitdir:   \n").unwrap();
        fs::write(empty_wt.join("HEAD"), "ref: refs/heads/decoy\n").unwrap();
        fs::write(empty_wt.join("MERGE_HEAD"), "decoy\n").unwrap();

        // In-progress `REVERT_HEAD` promotes even without a local branch.
        let rev_git = top.join("reverting/.git");
        fs::create_dir_all(&rev_git).unwrap();
        fs::write(rev_git.join("HEAD"), "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n").unwrap();
        fs::write(rev_git.join("REVERT_HEAD"), "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\n")
            .unwrap();

        let paths = vec![
            PathBuf::from("empty_gitdir"),
            PathBuf::from("reverting"),
            PathBuf::from("wt_proj"),
        ];
        let cancel = RepoCancelToken::new();
        let ordered: Vec<&str> = compute_scan_work_order(&top, &paths, None, &[], &cancel)
            .unwrap()
            .into_iter()
            .map(|i| paths[i].to_str().unwrap())
            .collect();
        assert_eq!(ordered, vec!["reverting", "wt_proj", "empty_gitdir"]);

        // Pre-cancelled token returns `None`.
        cancel.cancel();
        assert_eq!(compute_scan_work_order(&top, &paths, None, &[], &cancel), None);
    }

    #[test]
    fn frequently_modified_dirs_defaults_validation_and_bidirectional_matching() {
        assert_eq!(
            default_repo_frequently_modified_dirs(),
            vec!["frameworks/base", "frameworks/native", "cts", "build"]
        );

        assert!(validate_frequently_modified_dir("").is_ok());
        assert!(validate_frequently_modified_dir("   ").is_ok());
        assert!(validate_frequently_modified_dir("frameworks/base").is_ok());
        assert!(validate_frequently_modified_dir("  ./frameworks/base/  ").is_ok());
        assert!(validate_frequently_modified_dir("build\\soong").is_ok());
        assert!(validate_frequently_modified_dir(".").is_err());
        assert!(validate_frequently_modified_dir("/").is_err());
        assert!(validate_frequently_modified_dir("../frameworks/base").is_err());
        assert!(validate_frequently_modified_dir("frameworks/../base").is_err());

        let paths: Vec<PathBuf> = [
            "art",
            "build/make",
            "build/soong",
            "buildables",
            "cts",
            "external/foo",
            "frameworks",
            "frameworks/base",
            "frameworks/base/packages/sub",
            "frameworks/base2",
            "frameworks/native",
        ]
        .into_iter()
        .map(PathBuf::from)
        .collect();

        let matched = |entries: &[&str]| -> Vec<&str> {
            let owned: Vec<String> = entries.iter().map(|s| (*s).to_owned()).collect();
            let flags = compute_frequently_modified_flags(&paths, &owned);
            paths
                .iter()
                .zip(flags)
                .filter(|&(_, ok)| ok)
                .map(|(p, _)| p.to_str().unwrap())
                .collect()
        };

        // Forward prefix matches whole path components only ("build" -> "build/*", not "buildables").
        assert_eq!(matched(&["build"]), vec!["build/make", "build/soong"]);

        // Reverse match promotes the deepest enclosing git project ("frameworks/base", not outer
        // "frameworks"), while also forward-matching nested git projects under the entry.
        assert_eq!(
            matched(&["frameworks/base/packages"]),
            vec!["frameworks/base", "frameworks/base/packages/sub"]
        );

        // Exact match on a nested git project must not also promote its outer ancestor project.
        assert_eq!(
            matched(&["frameworks/base"]),
            vec!["frameworks/base", "frameworks/base/packages/sub"]
        );

        // Reverse match when no nested child project exists promotes only the enclosing project.
        assert_eq!(
            matched(&["frameworks/native/services/surfaceflinger"]),
            vec!["frameworks/native"]
        );

        // Leading/trailing/repeated slashes, `./`, backslashes, and whitespace normalize cleanly;
        // empty, `.`, `/`, and `..` entries are ignored and never match all projects.
        assert_eq!(
            matched(&["", "   ", ".", "/", "../art", " ./external\\foo// "]),
            vec!["external/foo"]
        );
    }

    #[test]
    fn compute_scan_work_order_prioritizes_frequently_modified_dirs_in_highest_tier() {
        let tmp = tempfile::tempdir().unwrap();
        let top = tmp.path().join("ws");
        let repo_projects = top.join(".repo/projects");
        fs::create_dir_all(&repo_projects).unwrap();
        let mref = "refs/remotes/m/main";
        let synced_oid = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let other_oid = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let base_time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);

        let make_files_git = |rel: &str, head: &str, idx_bytes: usize| {
            let gd = repo_projects.join(format!("{rel}.git"));
            fs::create_dir_all(gd.join("refs/remotes/m")).unwrap();
            fs::write(gd.join("HEAD"), format!("{head}\n")).unwrap();
            fs::write(gd.join(mref), format!("{synced_oid}\n")).unwrap();
            write_file_with_mtime(&gd.join("index"), &vec![0u8; idx_bytes], base_time);
        };

        // Tier 0: frequently modified + likely changed (small & large).
        make_files_git("build/soong", "ref: refs/heads/topic", 100);
        make_files_git("frameworks/base", other_oid, 400);

        // Tier 1: frequently modified + clean (including an explicitly prioritized `external/*`
        // project that must override `DEPRIORITIZED_TOP_DIRS`).
        make_files_git("build/make", synced_oid, 300);
        make_files_git("cts", synced_oid, 800);
        make_files_git("external/priority_dep", synced_oid, 50);

        // Tier 2: other likely-changed projects (not in frequently modified list).
        make_files_git("packages/apps/Settings", "ref: refs/heads/work", 5_000);

        // Tier 3: normal clean projects (`buildables` must not match `"build"`).
        make_files_git("art", synced_oid, 2_000);
        make_files_git("buildables", synced_oid, 9_000);

        // Tier 4: remaining deprioritized projects.
        make_files_git("external/other", synced_oid, 50_000);

        let mut paths: Vec<PathBuf> = [
            "art",
            "build/make",
            "build/soong",
            "buildables",
            "cts",
            "external/other",
            "external/priority_dep",
            "frameworks/base",
            "packages/apps/Settings",
        ]
        .into_iter()
        .map(PathBuf::from)
        .collect();
        paths.sort();

        let freq = vec![
            "frameworks/base/packages".to_owned(),
            "build".to_owned(),
            "cts".to_owned(),
            "external/priority_dep".to_owned(),
        ];
        let cancel = RepoCancelToken::new();
        let ordered: Vec<&str> = compute_scan_work_order(&top, &paths, Some(mref), &freq, &cancel)
            .unwrap()
            .into_iter()
            .map(|i| paths[i].to_str().unwrap())
            .collect();

        assert_eq!(
            ordered,
            vec![
                // Tier 0: frequently modified + likely changed (LPT: 400, 100)
                "frameworks/base",
                "build/soong",
                // Tier 1: frequently modified + clean (LPT: 800, 300, 50)
                "cts",
                "build/make",
                "external/priority_dep",
                // Tier 2: other likely changed
                "packages/apps/Settings",
                // Tier 3: normal (LPT: 9000, 2000)
                "buildables",
                "art",
                // Tier 4: deprioritized
                "external/other",
            ]
        );
    }

    #[test]
    fn preview_abbreviates_hashes_to_eight_chars_when_core_abbrev_is_40() {
        let tmp = tempfile::tempdir().unwrap();
        init_repo_with_remote(tmp.path());
        let proj = tmp.path().join("proj");
        fs::write(proj.join("a.txt"), "v2\n").unwrap();
        run_git(&proj, &["add", "a.txt"]);
        run_git(&proj, &["commit", "-q", "-m", "local change"]);
        run_git(&proj, &["config", "core.abbrev", "40"]);
        let full_head = run_git(&proj, &["rev-parse", "HEAD"]);
        assert_eq!(full_head.len(), 40);

        let preview = build_repo_project_preview(
            &proj,
            true,
            1,
            None,
            false,
            &RepoCancelToken::new(),
        )
        .unwrap();
        assert!(
            preview.contains(&full_head[..8]),
            "expected 8-char hash prefix in preview:\n{preview}"
        );
        assert!(
            !preview.contains(&full_head),
            "did not expect full 40-char hash in preview:\n{preview}"
        );
    }

    #[test]
    fn inspect_repo_project_emits_partial_status_only_when_head_differs_from_remote() {
        let tmp = tempfile::tempdir().unwrap();
        init_repo_with_remote(tmp.path());
        let proj = tmp.path().join("proj");
        let cancel = RepoCancelToken::new();

        // 1. Synced clean and synced dirty-only repos emit no partial update.
        let mut partials = Vec::new();
        let clean = inspect_repo_project_with_manifest_ref(
            tmp.path(),
            Path::new("proj"),
            None,
            &[],
            &cancel,
            |p| partials.push(p),
        )
        .unwrap();
        assert!(partials.is_empty());
        assert!(clean.scanned && !clean.is_changed());

        fs::write(proj.join("a.txt"), "dirty\n").unwrap();
        let dirty_only = inspect_repo_project_with_manifest_ref(
            tmp.path(),
            Path::new("proj"),
            None,
            &[],
            &cancel,
            |p| partials.push(p),
        )
        .unwrap();
        assert!(partials.is_empty());
        assert!(dirty_only.scanned && dirty_only.dirty_files == 1 && !dirty_only.head_not_remote);

        // 2. Diverged branch with both a local commit and a dirty file emits an
        //    early partial status (`scanned == false`, `dirty_files == 0`) with
        //    branch + commit count, followed by the final `scanned == true` status.
        run_git(&proj, &["checkout", "-q", "-b", "topic"]);
        run_git(&proj, &["add", "a.txt"]);
        run_git(&proj, &["commit", "-q", "-m", "local commit"]);
        fs::write(proj.join("uncommitted.txt"), "wip\n").unwrap();
        let final_st = inspect_repo_project_with_manifest_ref(
            tmp.path(),
            Path::new("proj"),
            None,
            &[],
            &cancel,
            |p| partials.push(p),
        )
        .unwrap();
        assert_eq!(partials.len(), 1);
        assert!(!partials[0].scanned);
        assert!(partials[0].head_not_remote);
        assert_eq!(partials[0].local_commits, 1);
        assert_eq!(partials[0].dirty_files, 0);
        assert_eq!(partials[0].branch.as_deref(), Some("topic"));
        assert!(final_st.scanned);
        assert!(final_st.head_not_remote);
        assert_eq!(final_st.local_commits, 1);
        assert_eq!(final_st.dirty_files, 1);
        assert_eq!(final_st.branch.as_deref(), Some("topic"));

        // 3. Detached diverged HEAD emits a partial status with `branch == None`.
        partials.clear();
        run_git(&proj, &["checkout", "-q", "--detach", "HEAD"]);
        let detached = inspect_repo_project_with_manifest_ref(
            tmp.path(),
            Path::new("proj"),
            None,
            &[],
            &cancel,
            |p| partials.push(p),
        )
        .unwrap();
        assert_eq!(partials.len(), 1);
        assert!(!partials[0].scanned && partials[0].head_not_remote);
        assert_eq!(partials[0].branch, None);
        assert_eq!(partials[0].local_commits, 1);
        assert!(detached.scanned && detached.dirty_files == 1);

        // 4. Reftable layout falls back to `git symbolic-ref -q HEAD` and preserves the branch.
        run_git(&proj, &["checkout", "-q", "topic"]);
        let fake_reftable = proj.join(".git/reftable");
        let created_fake = !fake_reftable.exists();
        if created_fake {
            fs::create_dir(&fake_reftable).unwrap();
        }
        assert_eq!(
            detect_current_branch(tmp.path(), Path::new("proj"), &proj, &cancel),
            Some(Some("topic".into()))
        );
        if created_fake {
            fs::remove_dir(&fake_reftable).unwrap();
        }

        // 5. `local_branch_name` rejects bare `refs/heads/` and `.invalid`.
        assert_eq!(local_branch_name("refs/heads/"), None);
        assert_eq!(local_branch_name("refs/heads/.invalid"), None);
        assert_eq!(local_branch_name("refs/tags/v1"), None);
        assert_eq!(local_branch_name("refs/heads/feature/x"), Some("feature/x"));
    }

    #[test]
    fn tags_fallback_persists_and_excludes_tagged_commits_in_preview() {
        let tmp = tempfile::tempdir().unwrap();
        let proj = tmp.path().join("tagged_only");
        fs::create_dir_all(&proj).unwrap();
        run_git(&proj, &["init", "-q", "-b", "main"]);
        run_git(&proj, &["config", "user.email", "dev@example.com"]);
        run_git(&proj, &["config", "user.name", "Dev"]);
        fs::write(proj.join("f.txt"), "base\n").unwrap();
        run_git(&proj, &["add", "f.txt"]);
        run_git(&proj, &["commit", "-q", "-m", "base_commit"]);
        fs::write(proj.join("f.txt"), "tagged\n").unwrap();
        run_git(&proj, &["add", "f.txt"]);
        run_git(&proj, &["commit", "-q", "-m", "tagged_commit"]);
        run_git(&proj, &["tag", "v1"]);

        let cancel = RepoCancelToken::new();
        let at_tag = inspect_repo_project(tmp.path(), Path::new("tagged_only"), &cancel).unwrap();
        assert!(!at_tag.head_not_remote);
        assert_eq!(at_tag.local_commits, 0);
        assert_eq!(at_tag.compare_ref, None);
        assert!(at_tag.used_tags_fallback);

        // One commit ahead of the sole tag persists `used_tags_fallback` and limits
        // the preview's "Local commits" section to commits strictly ahead of `--tags`.
        fs::write(proj.join("f.txt"), "ahead\n").unwrap();
        run_git(&proj, &["add", "f.txt"]);
        run_git(&proj, &["commit", "-q", "-m", "ahead_only_commit"]);
        let ahead = inspect_repo_project(tmp.path(), Path::new("tagged_only"), &cancel).unwrap();
        assert!(ahead.head_not_remote);
        assert_eq!(ahead.local_commits, 1);
        assert_eq!(ahead.compare_ref, None);
        assert!(ahead.used_tags_fallback);

        let preview = build_repo_project_preview(&proj, true, 1, None, true, &cancel).unwrap();
        let local_section = preview
            .split("Local commits (1):")
            .nth(1)
            .and_then(|rest| rest.split("Recent commits:").next())
            .expect("expected Local commits section before Recent commits");
        assert!(local_section.contains("ahead_only_commit"), "{local_section}");
        assert!(!local_section.contains("tagged_commit"), "{local_section}");
        assert!(!local_section.contains("base_commit"), "{local_section}");

        // Detaching behind the tag reports 0 commits ahead of tags rather than remotes.
        run_git(&proj, &["checkout", "-q", "--detach", "v1~1"]);
        let behind = inspect_repo_project(tmp.path(), Path::new("tagged_only"), &cancel).unwrap();
        assert!(behind.head_not_remote);
        assert_eq!(behind.local_commits, 0);
        assert!(behind.used_tags_fallback);
        let behind_preview =
            build_repo_project_preview(&proj, true, 0, None, true, &cancel).unwrap();
        assert!(
            behind_preview.contains("0 commits ahead of tags"),
            "{behind_preview}"
        );
        assert!(
            !behind_preview.contains("ahead of remotes"),
            "{behind_preview}"
        );
    }

    #[test]
    fn files_fast_path_rev_parse_probe_and_show_ref_errors_behave_cleanly() {
        let tmp = tempfile::tempdir().unwrap();
        let proj = tmp.path().join("proj");
        fs::create_dir_all(&proj).unwrap();
        let init_files_ok = Command::new("git")
            .current_dir(&proj)
            .args(["init", "--ref-format=files", "-q", "-b", "main"])
            .status()
            .is_ok_and(|s| s.success());
        if !init_files_ok {
            run_git(&proj, &["init", "-q", "-b", "main"]);
        }
        run_git(&proj, &["config", "user.email", "dev@example.com"]);
        run_git(&proj, &["config", "user.name", "Dev"]);
        fs::write(proj.join("a.txt"), "v1\n").unwrap();
        run_git(&proj, &["add", "a.txt"]);
        run_git(&proj, &["commit", "-q", "-m", "initial"]);
        let git_dir = proj.join(".git");
        let mref = "refs/remotes/m/main";
        let cancel = RepoCancelToken::new();
        let head_oid = run_git(&proj, &["rev-parse", "HEAD"]);
        run_git(&proj, &["update-ref", mref, &head_oid]);

        // Matching branch HEAD hits the files-backend match while preserving branch name.
        assert!(check_files_head(&git_dir, &git_dir, Some(mref)).matches_manifest);
        let plan = compute_scan_work_plan(
            tmp.path(),
            &[PathBuf::from("proj")],
            Some(mref),
            &[],
            &cancel,
        )
        .unwrap();
        assert_eq!(plan.head_matches_manifest, vec![true]);
        let on_branch = inspect_repo_project_with_manifest_ref(
            tmp.path(),
            Path::new("proj"),
            Some(mref),
            &[],
            &cancel,
            |_| panic!("synced branch must not emit partial update"),
        )
        .unwrap();
        assert!(!on_branch.head_not_remote);
        assert_eq!(on_branch.branch.as_deref(), Some("main"));
        assert_eq!(on_branch.compare_ref.as_deref(), Some(mref));
        assert_eq!(on_branch.dirty_files, 0);

        // Detached matching HEAD preserves `branch == None` and still detects dirty files.
        run_git(&proj, &["checkout", "-q", "--detach", "HEAD"]);
        fs::write(proj.join("dirty.txt"), "x\n").unwrap();
        assert!(check_files_head(&git_dir, &git_dir, Some(mref)).matches_manifest);
        let detached = inspect_repo_project_with_manifest_ref(
            tmp.path(),
            Path::new("proj"),
            Some(mref),
            &[],
            &cancel,
            |_| {},
        )
        .unwrap();
        assert!(!detached.head_not_remote);
        assert_eq!(detached.branch, None);
        assert_eq!(detached.dirty_files, 1);
        fs::remove_file(proj.join("dirty.txt")).unwrap();

        // Unpeeled loose annotated tag OID differs from commit HEAD so files fast path
        // falls through to `git rev-parse`, which peels `^{commit}` cleanly.
        run_git(&proj, &["tag", "-a", "rel-tag", "-m", "release"]);
        let tag_oid = run_git(&proj, &["rev-parse", "refs/tags/rel-tag"]);
        assert_ne!(tag_oid, head_oid);
        run_git(&proj, &["update-ref", "--no-deref", mref, &tag_oid]);
        assert!(!check_files_head(&git_dir, &git_dir, Some(mref)).matches_manifest);
        assert!(matches!(
            probe_head_and_manifest_commits(&proj, mref, &cancel),
            HeadManifestProbe::Resolved(false)
        ));
        let tagged_status = inspect_repo_project_with_manifest_ref(
            tmp.path(),
            Path::new("proj"),
            Some(mref),
            &[],
            &cancel,
            |_| {},
        )
        .unwrap();
        assert!(!tagged_status.head_not_remote);
        assert_eq!(tagged_status.compare_ref.as_deref(), Some(mref));

        // Missing manifest ref triggers `Fallback` so `git show-ref` checks other remotes.
        assert!(matches!(
            probe_head_and_manifest_commits(&proj, "refs/remotes/m/missing", &cancel),
            HeadManifestProbe::Fallback
        ));
        let fallback_status = inspect_repo_project_with_manifest_ref(
            tmp.path(),
            Path::new("proj"),
            Some("refs/remotes/m/missing"),
            &[],
            &cancel,
            |_| {},
        )
        .unwrap();
        assert!(!fallback_status.head_not_remote);
        assert_eq!(fallback_status.compare_ref, None);

        // `parse_rev_parse_head_manifest` validates strict two-OID + `--` framing.
        let oid_a = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let oid_b = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        assert_eq!(
            parse_rev_parse_head_manifest(&format!("{oid_a}\n{oid_a}\n--\n")),
            Some(false)
        );
        assert_eq!(
            parse_rev_parse_head_manifest(&format!("{oid_a}\n{oid_b}\n--\n")),
            Some(true)
        );
        assert_eq!(parse_rev_parse_head_manifest(&format!("{oid_a}\n{oid_b}\n")), None);
        assert_eq!(parse_rev_parse_head_manifest("not-an-oid\nnot-an-oid\n--\n"), None);

        // Fatal `git show-ref` error returns an error status without running `git status`.
        let broken = tmp.path().join("broken");
        fs::create_dir_all(&broken).unwrap();
        fs::write(broken.join(".git"), "gitdir: nonexistent_git_dir\n").unwrap();
        let broken_st = inspect_repo_project(tmp.path(), Path::new("broken"), &cancel).unwrap();
        assert!(broken_st.scanned);
        assert!(broken_st.error.is_some());
        assert_eq!(broken_st.branch, None);
        assert_eq!(broken_st.dirty_files, 0);

        #[cfg(unix)]
        {
            // Capped output drains excess bytes so the child exits cleanly without blocking.
            let mut big = Command::new("/bin/sh");
            big.args([
                "-c",
                "dd if=/dev/zero bs=1024 count=96 2>/dev/null | tr '\\0' 'x'",
            ]);
            let capped = run_fast_cancellable_output_capped(&mut big, Some(512), &cancel)
                .unwrap()
                .expect("not cancelled");
            assert!(capped.status.success());
            assert_eq!(capped.stdout.len(), 512);
            assert!(capped.stdout_truncated);

            let mut exact = Command::new("/bin/sh");
            exact.args(["-c", "dd if=/dev/zero bs=512 count=1 2>/dev/null | tr '\\0' 'y'"]);
            let not_capped = run_fast_cancellable_output_capped(&mut exact, Some(512), &cancel)
                .unwrap()
                .expect("not cancelled");
            assert!(not_capped.status.success());
            assert_eq!(not_capped.stdout.len(), 512);
            assert!(!not_capped.stdout_truncated);
        }
    }

    #[cfg(unix)]
    #[test]
    fn bounded_stdout_cancels_and_truncates_with_grandchild_holding_pipe() {
        let tmp = tempfile::tempdir().unwrap();
        let pid_file = tmp.path().join("grandchild.pid");
        let cancel = Arc::new(RepoCancelToken::new());
        let cancel_clone = Arc::clone(&cancel);
        let pid_file_wait = pid_file.clone();
        let killer = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline {
                if let Ok(text) = fs::read_to_string(&pid_file_wait) {
                    if let Ok(pid) = text.trim().parse::<u32>() {
                        cancel_clone.cancel();
                        return Some(pid);
                    }
                }
                thread::sleep(Duration::from_millis(10));
            }
            cancel_clone.cancel();
            None
        });

        let mut cmd = Command::new("/bin/sh");
        cmd.args([
            "-c",
            "sleep 30 & echo $! > \"$1.tmp\" && mv \"$1.tmp\" \"$1\"; wait",
            "sh",
        ])
        .arg(&pid_file);
        let start = Instant::now();
        let res = run_command_bounded_stdout(&mut cmd, 4096, &cancel);
        let grandchild_pid = killer.join().unwrap();
        assert!(res.is_err(), "expected cancellation error, got {res:?}");
        assert!(start.elapsed() < Duration::from_secs(3));

        if let Some(gpid) = grandchild_pid {
            extern "C" {
                fn kill(pid: std::ffi::c_int, sig: std::ffi::c_int) -> std::ffi::c_int;
            }
            let raw = std::ffi::c_int::try_from(gpid).unwrap();
            let deadline = Instant::now() + Duration::from_secs(2);
            let mut exited = false;
            while Instant::now() < deadline {
                // SAFETY: signal 0 only checks process existence.
                let rc = unsafe { kill(raw, 0) };
                if rc != 0 {
                    exited = true;
                    break;
                }
                #[cfg(target_os = "linux")]
                if let Ok(stat) = fs::read_to_string(format!("/proc/{gpid}/stat")) {
                    if stat.rsplit_once(") ").is_some_and(|(_, rest)| rest.starts_with('Z')) {
                        exited = true;
                        break;
                    }
                }
                thread::sleep(Duration::from_millis(10));
            }
            assert!(exited, "grandchild pid {gpid} survived cancellation");
        }

        // Overflow truncation also terminates a grandchild holding stdout open promptly.
        let overflow_cancel = RepoCancelToken::new();
        let mut overflow = Command::new("/bin/sh");
        overflow.args([
            "-c",
            "sleep 30 & dd if=/dev/zero bs=1024 count=32 2>/dev/null | tr '\\0' 'a'; wait",
        ]);
        let start = Instant::now();
        let (out, truncated) =
            run_command_bounded_stdout(&mut overflow, 512, &overflow_cancel).unwrap();
        assert!(truncated);
        assert_eq!(out.len(), 512);
        assert!(start.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn nested_project_ancestor_ignores_gitignored_and_detects_stray_sibling() {
        let tmp = tempfile::tempdir().unwrap();
        init_repo_with_remote(tmp.path());
        let proj = tmp.path().join("proj");
        fs::write(proj.join(".gitignore"), "*.ignored\n").unwrap();
        run_git(&proj, &["add", ".gitignore"]);
        run_git(&proj, &["commit", "-q", "-m", "ignore rule"]);
        run_git(&proj, &["push", "-q", "origin", "main"]);

        let nested = proj.join("outer/mid/sub");
        fs::create_dir_all(&nested).unwrap();
        run_git(&nested, &["init", "-q"]);
        fs::write(nested.join("inside.txt"), "nested\n").unwrap();
        fs::write(proj.join("outer/noise.ignored"), "ignored\n").unwrap();

        let nested_list = [PathBuf::from("outer/mid/sub")];
        let cancel = RepoCancelToken::new();
        let clean = inspect_repo_project_with_manifest_ref(
            tmp.path(),
            Path::new("proj"),
            None,
            &nested_list,
            &cancel,
            |_| {},
        )
        .unwrap();
        assert_eq!(clean.dirty_files, 0);
        assert!(!clean.is_changed());

        // Stray sibling file under the shared ancestor marks the parent dirty.
        let stray = proj.join("outer/stray.txt");
        fs::write(&stray, "untracked\n").unwrap();
        let dirty = inspect_repo_project_with_manifest_ref(
            tmp.path(),
            Path::new("proj"),
            None,
            &nested_list,
            &cancel,
            |_| {},
        )
        .unwrap();
        assert_eq!(dirty.dirty_files, 1);
        assert!(dirty.is_changed());
        fs::remove_file(&stray).unwrap();

        // A sibling directory sharing only a string prefix (`sub_extra`) is still dirty.
        let prefix_sibling = proj.join("outer/mid/sub_extra");
        fs::create_dir_all(&prefix_sibling).unwrap();
        fs::write(prefix_sibling.join("file.txt"), "stray\n").unwrap();
        let dirty_prefix = inspect_repo_project_with_manifest_ref(
            tmp.path(),
            Path::new("proj"),
            None,
            &nested_list,
            &cancel,
            |_| {},
        )
        .unwrap();
        assert_eq!(dirty_prefix.dirty_files, 1);
        fs::remove_dir_all(&prefix_sibling).unwrap();

        // An unlisted direct nested Git repository under the same ancestor stays clean.
        let other_git = proj.join("outer/other_git");
        fs::create_dir_all(&other_git).unwrap();
        run_git(&other_git, &["init", "-q"]);
        fs::write(other_git.join("inside.txt"), "nested\n").unwrap();
        let still_clean = inspect_repo_project_with_manifest_ref(
            tmp.path(),
            Path::new("proj"),
            None,
            &nested_list,
            &cancel,
            |_| {},
        )
        .unwrap();
        assert_eq!(still_clean.dirty_files, 0);

        // An empty sibling directory under the shared ancestor stays clean.
        fs::create_dir_all(proj.join("outer/empty_dir")).unwrap();
        let with_empty = inspect_repo_project_with_manifest_ref(
            tmp.path(),
            Path::new("proj"),
            None,
            &nested_list,
            &cancel,
            |_| {},
        )
        .unwrap();
        assert_eq!(with_empty.dirty_files, 0);

        // A deeper unlisted nested Git repo and an unsynced manifest ancestor stay clean.
        let deep_git = proj.join("outer/wrapper/deep_git");
        fs::create_dir_all(&deep_git).unwrap();
        run_git(&deep_git, &["init", "-q"]);
        fs::write(deep_git.join("inside.txt"), "nested\n").unwrap();
        let nested_with_unsynced = [
            PathBuf::from("outer/mid/sub"),
            PathBuf::from("outer/unsynced/missing_proj"),
            PathBuf::from("outer/mid/sub/inner_proj"),
        ];
        let with_deep = inspect_repo_project_with_manifest_ref(
            tmp.path(),
            Path::new("proj"),
            None,
            &nested_with_unsynced,
            &cancel,
            |_| {},
        )
        .unwrap();
        assert_eq!(with_deep.dirty_files, 0);

        // Adding a stray file next to the deeper nested Git repo flags the parent dirty.
        let deep_stray = proj.join("outer/wrapper/stray.txt");
        fs::write(&deep_stray, "dirty\n").unwrap();
        let dirty_deep = inspect_repo_project_with_manifest_ref(
            tmp.path(),
            Path::new("proj"),
            None,
            &nested_with_unsynced,
            &cancel,
            |_| {},
        )
        .unwrap();
        assert_eq!(dirty_deep.dirty_files, 1);
        fs::remove_file(&deep_stray).unwrap();

        // A fake `.git` file (not starting with `gitdir:`) does not exempt a sibling dir.
        let fake_git = proj.join("outer/wrapper/fake_git");
        fs::create_dir_all(&fake_git).unwrap();
        fs::write(fake_git.join(".git"), "").unwrap();
        fs::write(fake_git.join("real.txt"), "untracked\n").unwrap();
        let dirty_fake = inspect_repo_project_with_manifest_ref(
            tmp.path(),
            Path::new("proj"),
            None,
            &nested_with_unsynced,
            &cancel,
            |_| {},
        )
        .unwrap();
        assert_eq!(dirty_fake.dirty_files, 1);
        fs::remove_dir_all(&fake_git).unwrap();

        #[cfg(unix)]
        {
            // Symlinked intermediate ancestors (broken or pointing outside the repo)
            // must never be followed or hidden as clean unsynced directories.
            let broken_link = proj.join("outer/unsynced");
            std::os::unix::fs::symlink("/nonexistent-contra-target", &broken_link).unwrap();
            let dirty_broken = inspect_repo_project_with_manifest_ref(
                tmp.path(),
                Path::new("proj"),
                None,
                &nested_with_unsynced,
                &cancel,
                |_| {},
            )
            .unwrap();
            assert_eq!(dirty_broken.dirty_files, 1);
            fs::remove_file(&broken_link).unwrap();

            let external = tempfile::tempdir().unwrap();
            fs::write(external.path().join("outside.txt"), "x").unwrap();
            std::os::unix::fs::symlink(external.path(), &broken_link).unwrap();
            let dirty_ext = inspect_repo_project_with_manifest_ref(
                tmp.path(),
                Path::new("proj"),
                None,
                &nested_with_unsynced,
                &cancel,
                |_| {},
            )
            .unwrap();
            assert_eq!(dirty_ext.dirty_files, 1);
            fs::remove_file(&broken_link).unwrap();
        }
    }
}
