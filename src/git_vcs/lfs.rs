use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use super::{bytes_to_path_buf, git_command};

const CANCEL_WAIT_POLL_INTERVAL: Duration = Duration::from_millis(10);
pub(crate) const SUBPROCESS_STDERR_CAP: usize = 64 * 1024;
pub(crate) const SUBPROCESS_STDERR_DRAIN_WAIT: Duration = Duration::from_millis(250);

/// Waits for a registered child process while keeping cancellation atomic with
/// `active_pids` cleanup so PIDs are never killed after being reaped.
pub(super) fn wait_cancellable_child(
    cancel: &LfsCancelToken,
    child: &mut std::process::Child,
) -> io::Result<Option<std::process::ExitStatus>> {
    loop {
        if cancel.is_cancelled() {
            cancel.terminate_and_clear(child);
            return Ok(None);
        }
        match cancel.try_wait_and_clear(child) {
            Ok(Some(status)) => {
                if cancel.is_cancelled() {
                    return Ok(None);
                }
                return Ok(Some(status));
            }
            Ok(None) => thread::sleep(CANCEL_WAIT_POLL_INTERVAL),
            Err(err) => {
                cancel.terminate_and_clear(child);
                return Err(err);
            }
        }
    }
}

/// Maximum byte length of a Git LFS pointer file (matches git-lfs's 1024-byte cutoff).
pub const MAX_LFS_POINTER_BYTES: usize = 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LfsPointer {
    /// 64 lowercase ASCII hex digits (SHA-256 digest).
    pub oid: String,
    /// Declared object byte size from the `size` field.
    pub size: u64,
}

impl LfsPointer {
    pub fn short_oid(&self) -> &str {
        match self.oid.char_indices().nth(12) {
            Some((end, _)) => &self.oid[..end],
            None => &self.oid,
        }
    }

    pub fn to_pointer_bytes(&self) -> Vec<u8> {
        format!(
            "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize {}\n",
            self.oid, self.size
        )
        .into_bytes()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LfsFetchError {
    Cancelled,
    Failed(String),
}

fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Parses a Git LFS v1 pointer payload, returning `None` for non-pointer files.
pub fn parse_lfs_pointer(bytes: &[u8]) -> Option<LfsPointer> {
    if bytes.is_empty() || bytes.len() > MAX_LFS_POINTER_BYTES {
        return None;
    }
    let text = std::str::from_utf8(bytes).ok()?;
    let trimmed = text.strip_suffix('\n').unwrap_or(text);
    let trimmed = trimmed.strip_suffix('\r').unwrap_or(trimmed);

    let mut lines = trimmed.split('\n');
    let first_raw = lines.next()?;
    let first = first_raw.strip_suffix('\r').unwrap_or(first_raw);
    if !matches!(
        first,
        "version https://git-lfs.github.com/spec/v1"
            | "version https://hawser.github.com/spec/v1"
            | "version http://git-lfs.github.com/spec/v1"
    ) {
        return None;
    }

    let mut oid: Option<String> = None;
    let mut size: Option<u64> = None;
    for raw_line in lines {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if line.is_empty() {
            return None;
        }
        let (key, value) = line.split_once(' ')?;
        if key.is_empty()
            || value.is_empty()
            || value.contains('\r')
            || !key
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-')
        {
            return None;
        }
        match key {
            "version" => return None,
            "oid" => {
                if oid.is_some() {
                    return None;
                }
                let hex = value.strip_prefix("sha256:")?;
                if !is_valid_sha256_hex(hex) {
                    return None;
                }
                oid = Some(hex.to_owned());
            }
            "size" => {
                if size.is_some() || !value.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                size = Some(value.parse::<u64>().ok()?);
            }
            _ => {}
        }
    }

    Some(LfsPointer {
        oid: oid?,
        size: size?,
    })
}

pub(super) fn trim_trailing_newlines(mut raw: &[u8]) -> &[u8] {
    while let Some(&last) = raw.last() {
        if last == b'\n' || last == b'\r' {
            raw = &raw[..raw.len() - 1];
        } else {
            break;
        }
    }
    raw
}

fn git_common_dir(repo_root: &Path) -> Result<PathBuf, String> {
    let output = git_command(repo_root)
        .args(["rev-parse", "--git-common-dir"])
        .output()
        .map_err(|err| format!("Failed to invoke git rev-parse: {err}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("git rev-parse --git-common-dir failed: {}", stderr.trim()));
    }
    let raw = trim_trailing_newlines(&output.stdout);
    if raw.is_empty() {
        return Err("git rev-parse --git-common-dir returned an empty path.".into());
    }
    let path = bytes_to_path_buf(raw);
    if path.is_absolute() {
        Ok(path)
    } else {
        Ok(repo_root.join(path))
    }
}

/// Parses one line of `.git/objects/info/alternates`, supporting both raw paths
/// and Git's C-quoted path format (`"..."` with `\"`, `\\`, `\n`, `\t`, and octal escapes).
fn parse_git_alternate_line(line: &[u8]) -> Option<PathBuf> {
    if line.is_empty() || line.starts_with(b"#") {
        return None;
    }
    if !line.starts_with(b"\"") {
        return Some(bytes_to_path_buf(line));
    }
    if line.len() < 2 || !line.ends_with(b"\"") {
        return None;
    }
    let inner = &line[1..line.len() - 1];
    let mut out = Vec::with_capacity(inner.len());
    let mut i = 0usize;
    while i < inner.len() {
        if inner[i] != b'\\' {
            out.push(inner[i]);
            i += 1;
            continue;
        }
        i += 1;
        let esc = *inner.get(i)?;
        match esc {
            b'"' => {
                out.push(b'"');
                i += 1;
            }
            b'\\' => {
                out.push(b'\\');
                i += 1;
            }
            b'a' => {
                out.push(0x07);
                i += 1;
            }
            b'b' => {
                out.push(0x08);
                i += 1;
            }
            b'f' => {
                out.push(0x0c);
                i += 1;
            }
            b'n' => {
                out.push(b'\n');
                i += 1;
            }
            b'r' => {
                out.push(b'\r');
                i += 1;
            }
            b't' => {
                out.push(b'\t');
                i += 1;
            }
            b'v' => {
                out.push(0x0b);
                i += 1;
            }
            b'0'..=b'7' => {
                let d1 = inner.get(i + 1).copied()?;
                let d2 = inner.get(i + 2).copied()?;
                if !(b'0'..=b'7').contains(&d1) || !(b'0'..=b'7').contains(&d2) {
                    return None;
                }
                let val = ((esc - b'0') as u16) * 64
                    + ((d1 - b'0') as u16) * 8
                    + ((d2 - b'0') as u16);
                if val > 255 {
                    return None;
                }
                out.push(val as u8);
                i += 3;
            }
            _ => return None,
        }
    }
    Some(bytes_to_path_buf(&out))
}

fn lfs_storage_dirs(repo_root: &Path, common_dir: &Path) -> Vec<PathBuf> {
    // Query `lfs.storage` as a raw value (without `--path`) to match git-lfs, which
    // resolves relative paths against the common git dir without tilde expansion.
    let primary = git_command(repo_root)
        .args(["config", "--get", "lfs.storage"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| trim_trailing_newlines(&o.stdout).to_vec())
        .filter(|raw| !raw.is_empty())
        .map(|raw| {
            let configured = bytes_to_path_buf(&raw);
            if configured.is_absolute() {
                configured
            } else {
                common_dir.join(configured)
            }
        })
        .unwrap_or_else(|| common_dir.join("lfs"));

    let mut dirs = vec![primary];
    let objects_dir = common_dir.join("objects");
    if let Ok(raw_alts) = fs::read(objects_dir.join("info").join("alternates")) {
        for raw_line in raw_alts.split(|&b| b == b'\n') {
            let line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
            let Some(alt_path) = parse_git_alternate_line(line) else {
                continue;
            };
            let alt_objects = if alt_path.is_absolute() {
                alt_path
            } else {
                objects_dir.join(alt_path)
            };
            if alt_objects.file_name() == Some(OsStr::new("objects")) {
                if let Some(alt_git_dir) = alt_objects.parent() {
                    let alt_lfs = alt_git_dir.join("lfs");
                    if !dirs.contains(&alt_lfs) {
                        dirs.push(alt_lfs);
                    }
                }
            }
        }
    }
    dirs
}

/// Locates a Git LFS object in the repository's local LFS cache without
/// performing any network fetches.
pub fn find_local_lfs_object(
    repo_root: &Path,
    pointer: &LfsPointer,
) -> Result<Option<PathBuf>, String> {
    if !is_valid_sha256_hex(&pointer.oid) {
        return Ok(None);
    }
    let common_dir = git_common_dir(repo_root)?;
    let prefix1 = &pointer.oid[0..2];
    let prefix2 = &pointer.oid[2..4];
    for storage_dir in lfs_storage_dirs(repo_root, &common_dir) {
        let candidate = storage_dir
            .join("objects")
            .join(prefix1)
            .join(prefix2)
            .join(&pointer.oid);
        if fs::metadata(&candidate).is_ok_and(|meta| meta.file_type().is_file()) {
            return Ok(Some(candidate));
        }
    }
    Ok(None)
}

struct TrackedProcess {
    pid: u32,
    #[cfg(unix)]
    soft_signaled_at: Option<Instant>,
    terminated: bool,
    #[cfg(windows)]
    killer: Option<Child>,
}

fn remove_tracked_process(list: &mut Vec<TrackedProcess>, pid: u32) -> Option<TrackedProcess> {
    let pos = list.iter().position(|entry| entry.pid == pid)?;
    Some(list.swap_remove(pos))
}

/// Shared cancellation token for background Git subprocesses (Git LFS fetches
/// and Git Log Inject/Amend mutations).
///
/// Tracks active subprocess PIDs under a mutex shared with reaping so `cancel()`
/// can terminate each subprocess tree (including hooks and `git-lfs` grandchildren)
/// without risking signals to a reaped or reused PID.
#[derive(Default)]
pub struct LfsCancelToken {
    cancelled: AtomicBool,
    active_pids: Mutex<Vec<TrackedProcess>>,
}

impl LfsCancelToken {
    pub fn new() -> Self {
        Self::default()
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
                #[cfg(windows)]
                {
                    entry.killer = spawn_terminate_process_tree(entry.pid);
                }
                #[cfg(not(windows))]
                {
                    terminate_process_tree(entry.pid);
                }
            }
        }
    }

    /// Signals active subprocess trees to shut down gracefully (`SIGTERM` on Unix so
    /// Git's signal handlers can clean up `.lock` files before exiting), allowing
    /// `terminate_gracefully_and_clear` on the worker thread to escalate to `SIGKILL`
    /// only if the process ignores `SIGTERM` past the grace timeout.
    pub fn cancel_graceful(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        let mut guard = self.active_pids.lock().unwrap_or_else(|e| e.into_inner());
        for entry in guard.iter_mut() {
            if !entry.terminated {
                #[cfg(unix)]
                {
                    if entry.soft_signaled_at.is_none() {
                        entry.soft_signaled_at = Some(Instant::now());
                        soft_terminate_process_tree(entry.pid);
                    }
                }
                #[cfg(windows)]
                {
                    entry.terminated = true;
                    entry.killer = spawn_terminate_process_tree(entry.pid);
                }
                #[cfg(not(any(unix, windows)))]
                {
                    entry.terminated = true;
                    terminate_process_tree(entry.pid);
                }
            }
        }
    }

    pub(crate) fn register_pid(&self, pid: u32) -> bool {
        let mut guard = self.active_pids.lock().unwrap_or_else(|e| e.into_inner());
        if self.cancelled.load(Ordering::SeqCst) {
            drop(guard);
            #[cfg(windows)]
            if let Some(mut killer) = spawn_terminate_process_tree(pid) {
                let _ = killer.wait();
            }
            #[cfg(not(windows))]
            terminate_process_tree(pid);
            return false;
        }
        guard.push(TrackedProcess {
            pid,
            #[cfg(unix)]
            soft_signaled_at: None,
            terminated: false,
            #[cfg(windows)]
            killer: None,
        });
        true
    }

    /// Registers `pid` for a mutating Git command; if cancellation was already
    /// requested, sends `SIGTERM` on Unix instead of immediate `SIGKILL` so the
    /// caller can wait cleanly via `terminate_gracefully_and_clear`.
    pub(crate) fn register_pid_graceful(&self, pid: u32) -> bool {
        let mut guard = self.active_pids.lock().unwrap_or_else(|e| e.into_inner());
        let already_cancelled = self.cancelled.load(Ordering::SeqCst);
        #[cfg(unix)]
        let soft_signaled_at = if already_cancelled {
            soft_terminate_process_tree(pid);
            Some(Instant::now())
        } else {
            None
        };
        guard.push(TrackedProcess {
            pid,
            #[cfg(unix)]
            soft_signaled_at,
            terminated: false,
            #[cfg(windows)]
            killer: None,
        });
        !already_cancelled
    }

    pub(crate) fn try_wait_and_clear(&self, child: &mut Child) -> io::Result<Option<ExitStatus>> {
        let pid = child.id();
        let mut guard = self.active_pids.lock().unwrap_or_else(|e| e.into_inner());
        #[cfg(unix)]
        if guard
            .iter()
            .any(|e| e.pid == pid && e.soft_signaled_at.is_some())
        {
            // Defer reaping to `terminate_gracefully_and_clear` so any surviving
            // grandchildren in `-pgid` receive the full grace-and-SIGKILL lifecycle.
            return Ok(None);
        }
        let res = child.try_wait()?;
        if res.is_some() {
            #[cfg(windows)]
            let killer = remove_tracked_process(&mut guard, pid).and_then(|e| e.killer);
            #[cfg(not(windows))]
            let _ = remove_tracked_process(&mut guard, pid);
            drop(guard);
            #[cfg(windows)]
            if let Some(mut killer) = killer {
                let _ = killer.wait();
            }
        }
        Ok(res)
    }

    pub(crate) fn terminate_and_clear(&self, child: &mut Child) {
        let pid = child.id();
        #[cfg(windows)]
        {
            let killer = {
                let mut guard = self.active_pids.lock().unwrap_or_else(|e| e.into_inner());
                match remove_tracked_process(&mut guard, pid) {
                    Some(entry) if entry.terminated => entry.killer,
                    _ => spawn_terminate_process_tree(pid),
                }
            };
            if let Some(mut killer) = killer {
                let _ = killer.wait();
            }
        }
        #[cfg(not(windows))]
        {
            let mut guard = self.active_pids.lock().unwrap_or_else(|e| e.into_inner());
            let already_terminated =
                remove_tracked_process(&mut guard, pid).is_some_and(|e| e.terminated);
            if !already_terminated {
                terminate_process_tree(pid);
            }
            drop(guard);
        }
        let _ = child.kill();
        let _ = child.wait();
    }

    /// Gives `child` and its isolated process group up to `grace` after `SIGTERM` to
    /// remove Git lockfiles and exit cleanly, polling both `child` and any remaining
    /// grandchildren in `-pgid` (`kill(-pgid, 0)`) and escalating to `SIGKILL` if any
    /// member of the process group is still alive after `grace`.
    pub(crate) fn terminate_gracefully_and_clear(&self, child: &mut Child, grace: Duration) {
        #[cfg(unix)]
        {
            let pid = child.id();
            let started = {
                let mut guard = self.active_pids.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(entry) = guard.iter_mut().find(|e| e.pid == pid) {
                    if entry.terminated {
                        None
                    } else {
                        Some(*entry.soft_signaled_at.get_or_insert_with(|| {
                            soft_terminate_process_tree(pid);
                            Instant::now()
                        }))
                    }
                } else {
                    None
                }
            };

            if let Some(started) = started {
                let mut child_reaped = false;
                loop {
                    {
                        let mut guard = self.active_pids.lock().unwrap_or_else(|e| e.into_inner());
                        if !child_reaped {
                            if let Ok(Some(_)) = child.try_wait() {
                                child_reaped = true;
                            }
                        }
                        // In POSIX kernels, a PGID/SID cannot be reused for a new process
                        // while any live member remains in that process group, so probing
                        // `-pgid` remains race-free even after `child` itself exits.
                        let group_alive = process_group_has_live_members(pid);
                        if child_reaped && !group_alive {
                            let _ = remove_tracked_process(&mut guard, pid);
                            return;
                        }
                        if started.elapsed() >= grace {
                            let already_hard = remove_tracked_process(&mut guard, pid)
                                .is_some_and(|e| e.terminated);
                            if !already_hard && group_alive {
                                terminate_process_tree(pid);
                            }
                            break;
                        }
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                if !child_reaped {
                    let _ = child.kill();
                    let _ = child.wait();
                }
                let reap_wait = Instant::now();
                while reap_wait.elapsed() < Duration::from_millis(250)
                    && process_group_has_live_members(pid)
                {
                    thread::sleep(Duration::from_millis(5));
                }
                return;
            }
        }
        #[cfg(not(unix))]
        let _ = grace;

        self.terminate_and_clear(child);
    }
}

#[cfg(unix)]
pub(crate) fn configure_isolated_process_group(cmd: &mut Command) {
    use std::os::unix::process::CommandExt;
    extern "C" {
        fn setsid() -> i32;
    }
    // SAFETY: `setsid()` is async-signal-safe. Running the child in its own session
    // both creates a dedicated process group (`pgid == pid`) for clean tree cancellation
    // and detaches `/dev/tty` so `ssh`, hooks, or credential helpers cannot freeze on
    // `SIGTTIN` / `SIGTTOU` when `contra` is launched from a terminal.
    unsafe {
        cmd.pre_exec(|| {
            if setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

#[cfg(not(unix))]
pub(crate) fn configure_isolated_process_group(_cmd: &mut Command) {}

#[cfg(unix)]
fn process_group_has_live_members(pid: u32) -> bool {
    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    let Ok(pgid) = i32::try_from(pid) else {
        return false;
    };
    if pgid <= 0 {
        return false;
    }
    // SAFETY: Signal `0` performs an existence check on `-pgid` without delivering a signal.
    let rc = unsafe { kill(-pgid, 0) };
    rc == 0 || io::Error::last_os_error().kind() == io::ErrorKind::PermissionDenied
}

#[cfg(unix)]
fn signal_process_tree(pid: u32, sig: i32) {
    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    if let Ok(pgid) = i32::try_from(pid) {
        if pgid > 0 {
            // SAFETY: The child was spawned in a dedicated session/process group via
            // `setsid()`, so `-pgid` targets only that child's process group while
            // `active_pids` is locked prior to reaping.
            unsafe {
                kill(-pgid, sig);
            }
        }
    }
}

#[cfg(unix)]
fn soft_terminate_process_tree(pid: u32) {
    const SIGTERM: i32 = 15;
    signal_process_tree(pid, SIGTERM);
}

#[cfg(unix)]
fn terminate_process_tree(pid: u32) {
    const SIGKILL: i32 = 9;
    signal_process_tree(pid, SIGKILL);
}

#[cfg(windows)]
fn spawn_terminate_process_tree(pid: u32) -> Option<Child> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    Command::new("taskkill")
        .args(["/F", "/T", "/PID", &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .ok()
}

#[cfg(not(any(unix, windows)))]
fn terminate_process_tree(_pid: u32) {}

pub(super) fn trim_tail_to_cap(kept: &mut Vec<u8>, cap: usize) {
    if kept.len() <= cap {
        return;
    }
    let mut drop_n = kept.len() - cap;
    // Advance past a partial leading line when complete non-empty lines follow,
    // so summary parsing never mistakes a chopped progress line for an error.
    if kept[drop_n - 1] != b'\n' {
        if let Some(nl_offset) = kept[drop_n..].iter().position(|&b| b == b'\n') {
            let after_nl = drop_n + nl_offset + 1;
            if kept[after_nl..].iter().any(|b| !b.is_ascii_whitespace()) {
                drop_n = after_nl;
            }
        }
    }
    kept.drain(..drop_n);
}

fn append_tail_capped(kept: &mut Vec<u8>, data: &[u8], cap: usize) {
    kept.extend_from_slice(data);
    if kept.len() > cap.saturating_mul(2) {
        trim_tail_to_cap(kept, cap);
    }
}

pub(crate) struct SharedStderr {
    buf: Arc<Mutex<Vec<u8>>>,
    done_rx: Receiver<()>,
}

pub(crate) fn spawn_stderr_collector(
    mut stream: impl Read + Send + 'static,
    cap: usize,
) -> Option<SharedStderr> {
    let shared_buf = Arc::new(Mutex::new(Vec::new()));
    let worker_buf = Arc::clone(&shared_buf);
    let (done_tx, done_rx) = mpsc::channel();
    thread::Builder::new()
        .name("contra-lfs-stderr".into())
        .spawn(move || {
            let mut chunk = [0u8; 4096];
            loop {
                match stream.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => {
                        let mut kept = worker_buf.lock().unwrap_or_else(|e| e.into_inner());
                        append_tail_capped(&mut kept, &chunk[..n], cap);
                    }
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            let _ = done_tx.send(());
        })
        .ok()?;
    Some(SharedStderr {
        buf: shared_buf,
        done_rx,
    })
}

pub(crate) fn finish_stderr(collector: Option<SharedStderr>, cap: usize, wait_limit: Duration) -> Vec<u8> {
    let Some(collector) = collector else {
        return Vec::new();
    };
    // Wait briefly for normal EOF; if a lingering background daemon (such as an
    // `ssh ControlPersist` master) inherited the stderr pipe, return whatever was
    // captured instead of blocking the loader indefinitely.
    let _ = collector.done_rx.recv_timeout(wait_limit);
    let mut kept = collector.buf.lock().unwrap_or_else(|e| e.into_inner()).clone();
    trim_tail_to_cap(&mut kept, cap);
    kept
}

fn strip_verbose_smudge_prefix(line: &str) -> &str {
    // Strip git-lfs's redundant `<unknown file>` smudge wrapper so the underlying
    // SSH / HTTP / remote error is immediately visible in compact pane banners.
    const MARKER: &str = "Smudge error: Error downloading ";
    if let Some(idx) = line.find(MARKER) {
        let rest = &line[idx + MARKER.len()..];
        if let Some(close) = rest.find("): ") {
            let trimmed = rest[close + 3..].trim();
            if !trimmed.is_empty() {
                return trimmed;
            }
        }
    }
    line
}

pub(super) fn summarize_lfs_fetch_stderr(stderr: &[u8], status: ExitStatus) -> String {
    let text = String::from_utf8_lossy(stderr);
    let mut first_non_empty: Option<&str> = None;
    for raw_line in text.lines() {
        // Keep the latest non-empty carriage-return segment so terminal progress updates
        // and trailing '\r' characters never hide the actual error message.
        let Some(line) = raw_line.rsplit('\r').map(str::trim).find(|s| !s.is_empty()) else {
            continue;
        };
        if first_non_empty.is_none() {
            first_non_empty = Some(line);
        }
        if !line.starts_with("Downloading ")
            && !line.starts_with("Errors logged to ")
            && !line.starts_with("Use `git lfs logs")
        {
            return strip_verbose_smudge_prefix(line).to_owned();
        }
    }
    first_non_empty
        .map(|l| strip_verbose_smudge_prefix(l).to_owned())
        .unwrap_or_else(|| format!("git lfs smudge exited with {status}"))
}

fn is_custom_ssh_variant(val: &str) -> bool {
    let trimmed = val.trim();
    !trimmed.is_empty()
        && !trimmed.eq_ignore_ascii_case("auto")
        && !trimmed.eq_ignore_ascii_case("ssh")
}

pub(super) fn has_custom_ssh_in_config_z(stdout: &[u8]) -> bool {
    let mut last_ssh_command: Option<&[u8]> = None;
    let mut last_ssh_variant: Option<&[u8]> = None;
    for entry in stdout.split(|&b| b == 0) {
        if entry.is_empty() {
            continue;
        }
        let (key, val) = match entry.iter().position(|&b| b == b'\n') {
            Some(pos) => (&entry[..pos], &entry[pos + 1..]),
            None => (entry, &[][..]),
        };
        if key.eq_ignore_ascii_case(b"core.sshcommand") {
            last_ssh_command = Some(val);
        } else if key.eq_ignore_ascii_case(b"ssh.variant") {
            last_ssh_variant = Some(val);
        }
    }
    last_ssh_command.is_some_and(|v| v.iter().any(|b| !b.is_ascii_whitespace()))
        || last_ssh_variant.is_some_and(|v| is_custom_ssh_variant(&String::from_utf8_lossy(v)))
}

pub(super) fn has_custom_ssh_command(repo_root: &Path) -> bool {
    if std::env::var_os("GIT_SSH_COMMAND").is_some_and(|v| !v.is_empty())
        || std::env::var_os("GIT_SSH").is_some_and(|v| !v.is_empty())
        || std::env::var_os("GIT_SSH_VARIANT")
            .is_some_and(|v| is_custom_ssh_variant(&v.to_string_lossy()))
    {
        return true;
    }
    git_command(repo_root)
        .args([
            "config",
            "-z",
            "--get-regexp",
            "^(core\\.sshcommand|ssh\\.variant)$",
        ])
        .output()
        .is_ok_and(|o| o.status.success() && has_custom_ssh_in_config_z(&o.stdout))
}

/// Fetches a single Git LFS object into the repository's local LFS cache via
/// `git lfs smudge`, discarding stdout so large objects are never buffered in
/// memory, failing fast on SSH/network errors, and terminating the entire
/// subprocess group promptly if `cancel` is signalled.
pub fn fetch_local_lfs_object(
    repo_root: &Path,
    pointer: &LfsPointer,
    cancel: &LfsCancelToken,
) -> Result<PathBuf, LfsFetchError> {
    const MAX_STDERR_BYTES: usize = 64 * 1024;
    const STDERR_DRAIN_WAIT: Duration = Duration::from_millis(250);
    if cancel.is_cancelled() {
        return Err(LfsFetchError::Cancelled);
    }
    if !is_valid_sha256_hex(&pointer.oid) {
        return Err(LfsFetchError::Failed("Invalid Git LFS object ID.".into()));
    }

    let mut cmd = git_command(repo_root);
    cmd.env_remove("GIT_LFS_SKIP_SMUDGE")
        .env_remove("GIT_LFS_SKIP_DOWNLOAD_ERRORS")
        .env("GIT_TERMINAL_PROMPT", "0")
        .args([
            "-c",
            "lfs.skipdownloaderrors=false",
            "-c",
            "lfs.fetchexclude=",
            "-c",
            "lfs.fetchinclude=",
            "-c",
            "lfs.ssh.retries=0",
            "-c",
            "lfs.ssh.automultiplex=false",
            "-c",
            "lfs.transfer.maxretries=1",
            "-c",
            "lfs.transfer.maxretrydelay=0",
            "-c",
            "lfs.transfer.maxRetryTime=10",
            "-c",
            "lfs.dialtimeout=10",
            "-c",
            "lfs.tlstimeout=10",
            "-c",
            "lfs.activitytimeout=30",
        ]);
    // Provide non-interactive OpenSSH timeouts and disable ControlPersist daemon
    // spawning when the user has not configured a custom SSH command or variant,
    // so unreachable hosts or interactive prompts fail promptly without leaking
    // background ssh masters holding stderr open.
    if !has_custom_ssh_command(repo_root) {
        cmd.args([
            "-c",
            "core.sshCommand=ssh -o BatchMode=yes -o ConnectTimeout=10 -o ServerAliveInterval=15 -o ServerAliveCountMax=2 -o ControlPersist=no",
        ]);
    }
    cmd.args(["lfs", "smudge"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    configure_isolated_process_group(&mut cmd);

    let mut child = cmd
        .spawn()
        .map_err(|err| LfsFetchError::Failed(format!("Failed to invoke git lfs smudge: {err}")))?;

    if !cancel.register_pid(child.id()) {
        let _ = child.kill();
        let _ = child.wait();
        return Err(LfsFetchError::Cancelled);
    }

    let stderr_collector = child
        .stderr
        .take()
        .and_then(|stderr| spawn_stderr_collector(stderr, MAX_STDERR_BYTES));

    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(&pointer.to_pointer_bytes());
    }

    let status = loop {
        if cancel.is_cancelled() {
            cancel.terminate_and_clear(&mut child);
            return Err(LfsFetchError::Cancelled);
        }
        match cancel.try_wait_and_clear(&mut child) {
            Ok(Some(status)) => break status,
            Ok(None) => thread::sleep(Duration::from_millis(25)),
            Err(err) => {
                cancel.terminate_and_clear(&mut child);
                return Err(LfsFetchError::Failed(format!(
                    "Failed while waiting for git lfs smudge: {err}"
                )));
            }
        }
    };

    if cancel.is_cancelled() {
        return Err(LfsFetchError::Cancelled);
    }

    if !status.success() {
        let stderr_bytes = finish_stderr(stderr_collector, MAX_STDERR_BYTES, STDERR_DRAIN_WAIT);
        return Err(LfsFetchError::Failed(summarize_lfs_fetch_stderr(
            &stderr_bytes,
            status,
        )));
    }
    match find_local_lfs_object(repo_root, pointer) {
        Ok(Some(path)) => Ok(path),
        Ok(None) => Err(LfsFetchError::Failed(
            "git lfs smudge completed, but the object was not found in the local LFS cache.".into(),
        )),
        Err(err) => Err(LfsFetchError::Failed(err)),
    }
}

/// Formats a byte count into a compact human-readable label for notices and tooltips.
pub fn format_byte_size(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if (bytes as f64) < MIB {
        format!("{:.1} KiB", bytes as f64 / KIB)
    } else if (bytes as f64) < GIB {
        format!("{:.1} MiB", bytes as f64 / MIB)
    } else {
        format!("{:.2} GiB", bytes as f64 / GIB)
    }
}

