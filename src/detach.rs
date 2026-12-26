use std::ffi::OsString;
use std::process::ExitCode;

#[cfg(unix)]
use std::io::{self, Read as _, Write as _};
#[cfg(unix)]
use std::sync::{Arc, Mutex};

/// Internal environment variable passed to a detached child process on Unix.
/// Format: `<parent_pid>:<write_fd>`. Removed immediately upon startup in the child
/// before any background threads are spawned.
#[cfg(unix)]
const READY_FD_ENV: &str = "CONTRA_DETACH_READY_FD";

/// Internal environment variable used on Windows to prevent a detached child
/// from re-spawning itself.
#[cfg(windows)]
const DETACHED_ENV: &str = "CONTRA_DETACHED_CHILD";

#[cfg(unix)]
const STATUS_OK: u8 = 0x00;
#[cfg(unix)]
const STATUS_ERR: u8 = 0x01;
#[cfg(unix)]
const MAX_ERROR_MSG_BYTES: usize = 64 * 1024;

/// Whether this platform supports detaching `contra` from the launching terminal.
pub(crate) const SUPPORTED: bool = cfg!(any(unix, windows));

/// Notifier held by a detached child process to report GUI startup success or
/// failure back to the launching terminal process.
#[derive(Clone)]
pub(crate) struct ReadyNotifier {
    #[cfg(unix)]
    pipe: Arc<Mutex<Option<std::fs::File>>>,
}

impl ReadyNotifier {
    /// Signals to the waiting parent process that window and OpenGL setup
    /// succeeded so the parent can return to the terminal immediately.
    pub(crate) fn notify_ok(&self) {
        #[cfg(unix)]
        {
            let mut guard = self.pipe.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(mut file) = guard.take() {
                let _ = file.write_all(&[STATUS_OK]);
                let _ = file.flush();
            }
        }
    }

    /// Signals a startup error back to the waiting parent process so it can
    /// print the error on the terminal's stderr and exit with `exit_code`.
    /// Returns `true` when the error was written to an active parent readiness
    /// pipe, or `false` if startup readiness was already reported or unavailable.
    pub(crate) fn notify_err(&self, exit_code: u8, message: &str) -> bool {
        #[cfg(unix)]
        {
            let mut guard = self.pipe.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(mut file) = guard.take() {
                let code = if exit_code == 0 { 1 } else { exit_code };
                let msg_bytes = truncate_utf8(message, MAX_ERROR_MSG_BYTES);
                let mut payload = Vec::with_capacity(2 + msg_bytes.len());
                payload.push(STATUS_ERR);
                payload.push(code);
                payload.extend_from_slice(msg_bytes);
                let ok = file.write_all(&payload).is_ok();
                let _ = file.flush();
                return ok;
            }
            false
        }
        #[cfg(not(unix))]
        {
            let _ = (exit_code, message);
            false
        }
    }
}

/// Outcome of checking whether the current process was started as a detached
/// child of a launching `contra` process.
pub(crate) enum DetachStatus {
    /// No valid detached-handoff marker was present.
    NotDetached,
    /// The detached-handoff marker was present and removed. Contains a
    /// `ReadyNotifier` when the parent readiness pipe belongs to the current
    /// parent and is open, or `None` when the parent already exited or the
    /// descriptor is unavailable.
    Detached(Option<ReadyNotifier>),
}

/// Checks whether the current process is a detached child launched by a parent
/// `contra` process and, if so, removes the internal handoff environment variable
/// and returns its [`DetachStatus`].
///
/// Must be called near the start of `main()` before spawning any threads.
pub(crate) fn take_ready_notifier() -> DetachStatus {
    #[cfg(unix)]
    {
        unix_impl::take_ready_notifier()
    }
    #[cfg(windows)]
    {
        windows_impl::take_ready_notifier()
    }
    #[cfg(not(any(unix, windows)))]
    {
        DetachStatus::NotDetached
    }
}

/// Re-launches the current `contra` executable in a detached session with
/// `stdin`/`stdout` redirected to null and `stderr` captured in a private temp
/// log file (falling back to null), waits until window initialization succeeds
/// or fails (on Unix), and returns the exit code for the terminal parent
/// process.
pub(crate) fn spawn_detached_and_wait(raw_args: &[OsString]) -> ExitCode {
    #[cfg(unix)]
    {
        unix_impl::spawn_detached_and_wait(raw_args)
    }
    #[cfg(windows)]
    {
        windows_impl::spawn_detached_and_wait(raw_args)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = raw_args;
        ExitCode::FAILURE
    }
}

/// Attaches a private temp `stderr` log file to `cmd` (and propagates its path
/// via [`crate::crash_log::STDERR_LOG_ENV`]), falling back to `Stdio::null()`
/// and clearing the env var if temp-file creation fails.
#[cfg(any(unix, windows))]
fn attach_stderr_log(cmd: &mut std::process::Command) -> Option<std::path::PathBuf> {
    match crate::crash_log::create_stderr_log_file() {
        Ok((path, file)) => {
            cmd.stderr(std::process::Stdio::from(file))
                .env(crate::crash_log::STDERR_LOG_ENV, &path);
            Some(path)
        }
        Err(_) => {
            cmd.stderr(std::process::Stdio::null())
                .env_remove(crate::crash_log::STDERR_LOG_ENV);
            None
        }
    }
}

#[cfg(unix)]
fn truncate_utf8(s: &str, max_bytes: usize) -> &[u8] {
    if s.len() <= max_bytes {
        return s.as_bytes();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s.as_bytes()[..end]
}

#[cfg(unix)]
mod unix_impl {
    use super::*;
    use std::ffi::{c_int, OsStr};
    use std::fs::File;
    use std::os::fd::{AsRawFd as _, FromRawFd as _, RawFd};
    use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};

    // Standard POSIX `fcntl` constants shared across Linux, macOS, and BSDs.
    const F_DUPFD: c_int = 0;
    const F_GETFD: c_int = 1;
    const F_SETFD: c_int = 2;
    const FD_CLOEXEC: c_int = 1;

    #[cfg(any(target_os = "linux", target_os = "android"))]
    const F_DUPFD_CLOEXEC: Option<c_int> = Some(1030);
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    const F_DUPFD_CLOEXEC: Option<c_int> = Some(67);
    #[cfg(any(target_os = "freebsd", target_os = "dragonfly"))]
    const F_DUPFD_CLOEXEC: Option<c_int> = Some(17);
    #[cfg(target_os = "openbsd")]
    const F_DUPFD_CLOEXEC: Option<c_int> = Some(10);
    #[cfg(target_os = "netbsd")]
    const F_DUPFD_CLOEXEC: Option<c_int> = Some(12);
    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "dragonfly",
        target_os = "openbsd",
        target_os = "netbsd",
    )))]
    const F_DUPFD_CLOEXEC: Option<c_int> = None;

    extern "C" {
        fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
        fn setsid() -> c_int;
        fn getppid() -> c_int;
    }

    #[derive(Debug, PartialEq, Eq)]
    pub(super) enum ReadyOutcome {
        Ok,
        Error { code: u8, message: String },
        UnexpectedEof,
    }

    pub(super) fn parse_ready_env(raw: &OsStr) -> Option<(u32, RawFd)> {
        let s = raw.to_str()?;
        let (ppid_str, fd_str) = s.split_once(':')?;
        let ppid = ppid_str.parse::<u32>().ok().filter(|&p| p > 0)?;
        let fd = fd_str.parse::<RawFd>().ok().filter(|&f| f > 2)?;
        Some((ppid, fd))
    }

    fn set_cloexec(fd: RawFd) -> io::Result<()> {
        let flags = unsafe { fcntl(fd, F_GETFD) };
        if flags < 0 {
            return Err(io::Error::last_os_error());
        }
        if unsafe { fcntl(fd, F_SETFD, flags | FD_CLOEXEC) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub(super) fn fd_is_open(fd: RawFd) -> bool {
        unsafe { fcntl(fd, F_GETFD) >= 0 }
    }

    #[cfg(test)]
    pub(super) fn fd_has_cloexec(fd: RawFd) -> bool {
        let flags = unsafe { fcntl(fd, F_GETFD) };
        flags >= 0 && (flags & FD_CLOEXEC) != 0
    }

    fn move_above_stdio(file: File) -> io::Result<File> {
        if file.as_raw_fd() > 2 {
            return Ok(file);
        }
        // Duplicate with close-on-exec atomically when supported; fall back to
        // `F_DUPFD` + `FD_CLOEXEC` only when the kernel rejects the command with `EINVAL`.
        if let Some(cmd) = F_DUPFD_CLOEXEC {
            let duped = unsafe { fcntl(file.as_raw_fd(), cmd, 3 as c_int) };
            if duped >= 0 {
                return Ok(unsafe { File::from_raw_fd(duped) });
            }
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::InvalidInput {
                return Err(err);
            }
        }
        let duped = unsafe { fcntl(file.as_raw_fd(), F_DUPFD, 3 as c_int) };
        if duped < 0 {
            return Err(io::Error::last_os_error());
        }
        let duped_file = unsafe { File::from_raw_fd(duped) };
        set_cloexec(duped_file.as_raw_fd())?;
        Ok(duped_file)
    }

    /// Creates a pipe with `FD_CLOEXEC` set atomically via `pipe2` on platforms
    /// with a fixed `O_CLOEXEC` value so concurrent spawns cannot inherit the
    /// write end.
    #[cfg(any(
        all(
            any(target_os = "linux", target_os = "android"),
            any(
                target_arch = "x86_64",
                target_arch = "x86",
                target_arch = "aarch64",
                target_arch = "arm",
                target_arch = "riscv64",
                target_arch = "powerpc64",
            ),
        ),
        target_os = "freebsd",
        target_os = "dragonfly",
        target_os = "openbsd",
        target_os = "netbsd",
    ))]
    fn create_cloexec_pipe() -> io::Result<(File, File)> {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        const O_CLOEXEC: c_int = 0x0008_0000;
        #[cfg(target_os = "freebsd")]
        const O_CLOEXEC: c_int = 0x0010_0000;
        #[cfg(target_os = "dragonfly")]
        const O_CLOEXEC: c_int = 0x0002_0000;
        #[cfg(target_os = "openbsd")]
        const O_CLOEXEC: c_int = 0x0001_0000;
        #[cfg(target_os = "netbsd")]
        const O_CLOEXEC: c_int = 0x0040_0000;

        extern "C" {
            fn pipe2(fds: *mut c_int, flags: c_int) -> c_int;
        }
        let mut fds: [c_int; 2] = [-1, -1];
        if unsafe { pipe2(fds.as_mut_ptr(), O_CLOEXEC) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { (File::from_raw_fd(fds[0]), File::from_raw_fd(fds[1])) })
    }

    #[cfg(not(any(
        all(
            any(target_os = "linux", target_os = "android"),
            any(
                target_arch = "x86_64",
                target_arch = "x86",
                target_arch = "aarch64",
                target_arch = "arm",
                target_arch = "riscv64",
                target_arch = "powerpc64",
            ),
        ),
        target_os = "freebsd",
        target_os = "dragonfly",
        target_os = "openbsd",
        target_os = "netbsd",
    )))]
    fn create_cloexec_pipe() -> io::Result<(File, File)> {
        extern "C" {
            fn pipe(fds: *mut c_int) -> c_int;
        }
        let mut fds: [c_int; 2] = [-1, -1];
        if unsafe { pipe(fds.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // Wrap immediately in `File` so any error path closes both descriptors.
        let read_file = unsafe { File::from_raw_fd(fds[0]) };
        let write_file = unsafe { File::from_raw_fd(fds[1]) };
        set_cloexec(read_file.as_raw_fd())?;
        set_cloexec(write_file.as_raw_fd())?;
        Ok((read_file, write_file))
    }

    pub(super) fn create_ready_pipe() -> io::Result<(File, File)> {
        // Keep both pipe ends `FD_CLOEXEC` in the parent so concurrent spawns
        // cannot inherit the write end; `pre_exec` clears `FD_CLOEXEC` on
        // `write_fd` exclusively in the target detached child.
        let (read_file, write_file) = create_cloexec_pipe()?;

        // If stdin/stdout/stderr were closed by the caller, pipe creation may assign
        // fd 0..=2. Move both ends above fd 2 so the internal pipe never aliases
        // stdio and `Command`'s `/dev/null` redirection cannot overwrite `write_fd`.
        let read_file = move_above_stdio(read_file)?;
        let write_file = move_above_stdio(write_file)?;
        Ok((read_file, write_file))
    }

    pub(super) fn take_ready_notifier_from(raw: Option<&OsStr>, actual_ppid: c_int) -> DetachStatus {
        let Some(raw) = raw else {
            return DetachStatus::NotDetached;
        };
        let Some((expected_ppid, fd)) = parse_ready_env(raw) else {
            return DetachStatus::NotDetached;
        };
        // Avoid closing `fd` when the parent PID mismatches because a stale env var
        // could name an unrelated inherited descriptor. Still report `Detached(None)`
        // so a child whose launching parent already exited never double-detaches.
        if actual_ppid <= 0 || actual_ppid as u32 != expected_ppid {
            return DetachStatus::Detached(None);
        }
        if !fd_is_open(fd) {
            return DetachStatus::Detached(None);
        }
        // Mark `FD_CLOEXEC` so background helper processes started during startup
        // prefetch never inherit the write end and keep the parent blocked on EOF.
        // Failure here is harmless to readiness delivery, so keep the descriptor.
        let _ = set_cloexec(fd);
        let file = unsafe { File::from_raw_fd(fd) };
        DetachStatus::Detached(Some(ReadyNotifier {
            pipe: Arc::new(Mutex::new(Some(file))),
        }))
    }

    pub(super) fn take_ready_notifier() -> DetachStatus {
        let raw = std::env::var_os(READY_FD_ENV);
        if raw.is_some() {
            // Remove immediately while single-threaded so child processes (git, editors)
            // never inherit the internal handoff variable.
            std::env::remove_var(READY_FD_ENV);
        }
        take_ready_notifier_from(raw.as_deref(), unsafe { getppid() })
    }

    pub(super) fn read_ready_outcome(read_file: &mut File) -> io::Result<ReadyOutcome> {
        let mut tag = [0u8; 1];
        loop {
            match read_file.read(&mut tag) {
                Ok(0) => return Ok(ReadyOutcome::UnexpectedEof),
                Ok(_) => break,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            }
        }
        match tag[0] {
            STATUS_OK => Ok(ReadyOutcome::Ok),
            STATUS_ERR => {
                let mut rest = Vec::new();
                read_file
                    .take((MAX_ERROR_MSG_BYTES + 1) as u64)
                    .read_to_end(&mut rest)?;
                let code = rest
                    .first()
                    .copied()
                    .filter(|&c| c != 0)
                    .unwrap_or(1);
                let message = if rest.len() > 1 {
                    String::from_utf8_lossy(&rest[1..]).into_owned()
                } else {
                    "failed to start window".into()
                };
                Ok(ReadyOutcome::Error { code, message })
            }
            _ => Ok(ReadyOutcome::UnexpectedEof),
        }
    }

    pub(super) fn spawn_detached_command(
        exe: &Path,
        args: &[OsString],
    ) -> io::Result<(Child, File, Option<PathBuf>)> {
        let (read_file, write_file) = create_ready_pipe()?;
        let write_fd = write_file.as_raw_fd();
        let ready_env = format!("{}:{write_fd}", std::process::id());

        let mut cmd = Command::new(exe);
        cmd.args(args)
            .env(READY_FD_ENV, ready_env)
            .stdin(Stdio::null())
            .stdout(Stdio::null());
        let stderr_log_path = attach_stderr_log(&mut cmd);

        // SAFETY: `setsid()` and `fcntl()` are async-signal-safe. Running the
        // detached GUI in its own session creates a fresh process group and detaches
        // from the terminal's controlling tty so `Ctrl+C` and closing the terminal
        // never terminate it; clearing `FD_CLOEXEC` on `write_fd` exposes the ready
        // pipe exclusively to this child.
        unsafe {
            cmd.pre_exec(move || {
                if setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                let flags = fcntl(write_fd, F_GETFD);
                if flags < 0 {
                    return Err(io::Error::last_os_error());
                }
                if fcntl(write_fd, F_SETFD, flags & !FD_CLOEXEC) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }

        let spawn_res = cmd.spawn();
        // Drop `cmd` (closing the parent's copy of the stderr handle) before
        // removing the temp file on spawn failure.
        drop(cmd);
        let child = match spawn_res {
            Ok(child) => child,
            Err(err) => {
                if let Some(path) = stderr_log_path {
                    let _ = std::fs::remove_file(path);
                }
                return Err(err);
            }
        };
        // Drop the parent's copy of the write end immediately so EOF is observed if
        // the child exits before signaling readiness.
        drop(write_file);
        Ok((child, read_file, stderr_log_path))
    }

    fn format_exit_detail(status: std::process::ExitStatus) -> String {
        if let Some(code) = status.code() {
            format!("exited with status {code}")
        } else if let Some(sig) = status.signal() {
            format!("terminated by signal {sig}")
        } else {
            "exited unexpectedly".into()
        }
    }

    pub(super) fn wait_for_detached_child(
        mut child: Child,
        mut read_file: File,
        stderr_log: Option<PathBuf>,
    ) -> ExitCode {
        let outcome = read_ready_outcome(&mut read_file);
        // Close the read end before waiting on the child so an oversized or
        // malformed writer can never block on a full pipe during `child.wait()`.
        drop(read_file);
        match outcome {
            Ok(ReadyOutcome::Ok) => ExitCode::SUCCESS,
            Ok(ReadyOutcome::Error { code, message }) => {
                let _ = child.wait();
                let kept_log = stderr_log
                    .as_deref()
                    .filter(|p| crate::crash_log::keep_or_remove_empty_stderr_log(p));
                if let Some(log_path) = kept_log {
                    eprintln!("contra: {message} (stderr log: {})", log_path.display());
                } else {
                    eprintln!("contra: {message}");
                }
                ExitCode::from(code)
            }
            Ok(ReadyOutcome::UnexpectedEof) => {
                let detail = match child.wait() {
                    Ok(status) => format_exit_detail(status),
                    Err(err) => format!("wait failed: {err}"),
                };
                let kept_log = stderr_log
                    .as_deref()
                    .filter(|p| crate::crash_log::keep_or_remove_empty_stderr_log(p));
                if let Some(log_path) = kept_log {
                    eprintln!(
                        "contra: failed to start window ({detail}); see {} or re-run with --wait for details",
                        log_path.display()
                    );
                } else {
                    eprintln!(
                        "contra: failed to start window ({detail}); re-run with --wait for details"
                    );
                }
                ExitCode::FAILURE
            }
            Err(err) => {
                eprintln!("contra: failed to read startup status: {err}");
                if matches!(child.try_wait(), Ok(Some(_))) {
                    if let Some(ref path) = stderr_log {
                        let _ = crate::crash_log::keep_or_remove_empty_stderr_log(path);
                    }
                }
                ExitCode::FAILURE
            }
        }
    }

    pub(super) fn spawn_detached_and_wait(raw_args: &[OsString]) -> ExitCode {
        let exe = match std::env::current_exe() {
            Ok(path) => path,
            Err(err) => {
                eprintln!("contra: failed to locate executable to detach: {err}");
                return ExitCode::FAILURE;
            }
        };
        let child_args = raw_args.get(1..).unwrap_or(&[]);
        match spawn_detached_command(&exe, child_args) {
            Ok((child, read_file, stderr_log)) => {
                wait_for_detached_child(child, read_file, stderr_log)
            }
            Err(err) => {
                eprintln!("contra: failed to detach process: {err}");
                ExitCode::FAILURE
            }
        }
    }
}

#[cfg(windows)]
mod windows_impl {
    use super::*;
    use std::os::windows::process::CommandExt as _;
    use std::process::{Command, Stdio};

    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

    pub(super) fn take_ready_notifier() -> DetachStatus {
        if std::env::var_os(DETACHED_ENV).is_none() {
            return DetachStatus::NotDetached;
        }
        std::env::remove_var(DETACHED_ENV);
        DetachStatus::Detached(Some(ReadyNotifier {}))
    }

    pub(super) fn spawn_detached_and_wait(raw_args: &[OsString]) -> ExitCode {
        let exe = match std::env::current_exe() {
            Ok(path) => path,
            Err(err) => {
                eprintln!("contra: failed to locate executable to detach: {err}");
                return ExitCode::FAILURE;
            }
        };
        let child_args = raw_args.get(1..).unwrap_or(&[]);
        let mut cmd = Command::new(exe);
        cmd.args(child_args)
            .env(DETACHED_ENV, "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
        let stderr_log_path = attach_stderr_log(&mut cmd);
        let spawn_res = cmd.spawn();
        // Close the parent's handle to the stderr log file before unlinking on failure.
        drop(cmd);
        match spawn_res {
            Ok(_child) => ExitCode::SUCCESS,
            Err(err) => {
                if let Some(path) = stderr_log_path {
                    let _ = std::fs::remove_file(path);
                }
                eprintln!("contra: failed to detach process: {err}");
                ExitCode::FAILURE
            }
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::unix_impl::*;
    use super::*;
    use std::ffi::OsStr;
    use std::path::Path;
    use std::time::{Duration, Instant};

    #[test]
    fn parse_ready_env_validates_pid_and_fd() {
        assert_eq!(parse_ready_env(OsStr::new("1234:5")), Some((1234, 5)));
        assert_eq!(parse_ready_env(OsStr::new("1:3")), Some((1, 3)));
        assert_eq!(parse_ready_env(OsStr::new("0:5")), None);
        assert_eq!(parse_ready_env(OsStr::new("1234:0")), None);
        assert_eq!(parse_ready_env(OsStr::new("1234:1")), None);
        assert_eq!(parse_ready_env(OsStr::new("1234:2")), None);
        assert_eq!(parse_ready_env(OsStr::new("1234:-1")), None);
        assert_eq!(parse_ready_env(OsStr::new("1234")), None);
        assert_eq!(parse_ready_env(OsStr::new("abc:5")), None);
        assert_eq!(parse_ready_env(OsStr::new("")), None);
    }

    #[test]
    fn ready_notifier_reports_ok_err_and_eof() {
        // OK signal completes without requiring EOF on the write end.
        let (mut read_file, write_file) = create_ready_pipe().unwrap();
        let notifier = ReadyNotifier {
            pipe: Arc::new(Mutex::new(Some(write_file))),
        };
        let clone_for_err = notifier.clone();
        notifier.notify_ok();
        // Subsequent error notifications after OK are ignored and report `false`.
        assert!(!clone_for_err.notify_err(1, "late error"));
        assert_eq!(read_ready_outcome(&mut read_file).unwrap(), ReadyOutcome::Ok);

        // Error signal propagates exit code and message, returning `true` once.
        let (mut read_file, write_file) = create_ready_pipe().unwrap();
        let notifier = ReadyNotifier {
            pipe: Arc::new(Mutex::new(Some(write_file))),
        };
        assert!(notifier.notify_err(2, "failed to start window: no display"));
        assert!(!notifier.notify_err(2, "duplicate error"));
        assert_eq!(
            read_ready_outcome(&mut read_file).unwrap(),
            ReadyOutcome::Error {
                code: 2,
                message: "failed to start window: no display".into(),
            }
        );

        // Zero exit code coerces to 1 and an empty message falls back cleanly.
        let (mut read_file, write_file) = create_ready_pipe().unwrap();
        let notifier = ReadyNotifier {
            pipe: Arc::new(Mutex::new(Some(write_file))),
        };
        assert!(notifier.notify_err(0, ""));
        assert_eq!(
            read_ready_outcome(&mut read_file).unwrap(),
            ReadyOutcome::Error {
                code: 1,
                message: "failed to start window".into(),
            }
        );

        // Dropping the notifier without signaling yields UnexpectedEof.
        let (mut read_file, write_file) = create_ready_pipe().unwrap();
        let notifier = ReadyNotifier {
            pipe: Arc::new(Mutex::new(Some(write_file))),
        };
        drop(notifier);
        assert_eq!(
            read_ready_outcome(&mut read_file).unwrap(),
            ReadyOutcome::UnexpectedEof
        );
    }

    #[test]
    fn truncate_utf8_and_malformed_ready_payloads_are_handled_safely() {
        // Multi-byte UTF-8 characters are never split mid-sequence.
        assert_eq!(truncate_utf8("abc", 10), b"abc");
        assert_eq!(truncate_utf8("aé", 2), b"a");
        assert_eq!(truncate_utf8("aé", 3), "aé".as_bytes());
        assert_eq!(truncate_utf8("🦀", 3), b"");
        assert_eq!(truncate_utf8("🦀", 4), "🦀".as_bytes());

        // Truncated STATUS_ERR with no exit code or message falls back to code 1.
        let (mut read_file, mut write_file) = create_ready_pipe().unwrap();
        write_file.write_all(&[STATUS_ERR]).unwrap();
        drop(write_file);
        assert_eq!(
            read_ready_outcome(&mut read_file).unwrap(),
            ReadyOutcome::Error {
                code: 1,
                message: "failed to start window".into(),
            }
        );

        // STATUS_ERR with code 0 and invalid UTF-8 coerces code to 1 and decodes lossily.
        let (mut read_file, mut write_file) = create_ready_pipe().unwrap();
        write_file.write_all(&[STATUS_ERR, 0, b'x', 0xff]).unwrap();
        drop(write_file);
        assert_eq!(
            read_ready_outcome(&mut read_file).unwrap(),
            ReadyOutcome::Error {
                code: 1,
                message: "x\u{fffd}".into(),
            }
        );

        // Unknown status tag is treated as UnexpectedEof.
        let (mut read_file, mut write_file) = create_ready_pipe().unwrap();
        write_file.write_all(&[0xff]).unwrap();
        drop(write_file);
        assert_eq!(
            read_ready_outcome(&mut read_file).unwrap(),
            ReadyOutcome::UnexpectedEof
        );
    }

    #[test]
    fn spawn_detached_command_returns_promptly_on_ok_in_new_session() {
        extern "C" {
            fn getsid(pid: i32) -> i32;
        }
        let parent_sid = unsafe { getsid(0) };

        // Child extracts the inherited ready fd from CONTRA_DETACH_READY_FD, writes
        // STATUS_OK (`\0`), and keeps running to verify the parent returns without
        // waiting for the child to exit or close the pipe.
        let script = concat!(
            "fd=${CONTRA_DETACH_READY_FD#*:}; ",
            "printf '\\000' > \"/dev/fd/${fd}\"; ",
            "exec sleep 30"
        );
        let args = vec![OsString::from("-c"), OsString::from(script)];
        let start = Instant::now();
        let (mut child, mut read_file, stderr_log) =
            spawn_detached_command(Path::new("/bin/sh"), &args).unwrap();
        let outcome = read_ready_outcome(&mut read_file).unwrap();
        let elapsed = start.elapsed();

        let child_pid = child.id() as i32;
        let child_sid = unsafe { getsid(child_pid) };
        let still_running = child.try_wait().unwrap().is_none();

        let _ = child.kill();
        let _ = child.wait();
        if let Some(path) = stderr_log {
            let _ = std::fs::remove_file(path);
        }

        assert_eq!(outcome, ReadyOutcome::Ok);
        assert!(
            elapsed < Duration::from_secs(5),
            "parent should return promptly without waiting for child sleep (took {elapsed:?})"
        );
        assert!(still_running, "detached child should still be running after OK");
        assert_eq!(child_sid, child_pid, "detached child must be a new session leader");
        assert_ne!(child_sid, parent_sid, "detached child must leave parent session");
    }

    #[test]
    fn spawn_detached_command_propagates_error_and_unexpected_exit() {
        // Explicit error payload from child.
        let err_script = concat!(
            "fd=${CONTRA_DETACH_READY_FD#*:}; ",
            "printf '\\001\\002no display' > \"/dev/fd/${fd}\"; ",
            "exit 2"
        );
        let args = vec![OsString::from("-c"), OsString::from(err_script)];
        let (mut child, mut read_file, stderr_log) =
            spawn_detached_command(Path::new("/bin/sh"), &args).unwrap();
        let outcome = read_ready_outcome(&mut read_file).unwrap();
        let _ = child.wait();
        if let Some(path) = stderr_log {
            let _ = std::fs::remove_file(path);
        }
        assert_eq!(
            outcome,
            ReadyOutcome::Error {
                code: 2,
                message: "no display".into(),
            }
        );

        // Immediate crash / exit without writing to ready fd also captures stderr.
        let crash_args = vec![
            OsString::from("-c"),
            OsString::from("echo 'fatal wayland error' >&2; exit 42"),
        ];
        let (mut child, mut read_file, stderr_log) =
            spawn_detached_command(Path::new("/bin/sh"), &crash_args).unwrap();
        let outcome = read_ready_outcome(&mut read_file).unwrap();
        let status = child.wait().unwrap();
        let stderr_path = stderr_log.expect("detached command should attach a stderr log file");
        let captured = std::fs::read_to_string(&stderr_path).unwrap();
        let _ = std::fs::remove_file(&stderr_path);
        assert_eq!(outcome, ReadyOutcome::UnexpectedEof);
        assert_eq!(status.code(), Some(42));
        assert!(
            captured.contains("fatal wayland error"),
            "detached stderr log should capture child stderr, got: {captured:?}"
        );
    }

    #[test]
    fn create_ready_pipe_sets_cloexec_above_stdio() {
        use std::os::fd::AsRawFd as _;

        let (read_file, write_file) = create_ready_pipe().unwrap();
        assert!(read_file.as_raw_fd() > 2);
        assert!(write_file.as_raw_fd() > 2);
        assert!(fd_has_cloexec(read_file.as_raw_fd()));
        assert!(fd_has_cloexec(write_file.as_raw_fd()));
    }

    #[test]
    fn take_ready_notifier_distinguishes_not_detached_and_stale_detached() {
        use std::os::fd::{AsRawFd as _, IntoRawFd as _};

        assert!(matches!(
            take_ready_notifier_from(None, 1234),
            DetachStatus::NotDetached
        ));
        assert!(matches!(
            take_ready_notifier_from(Some(OsStr::new("invalid")), 1234),
            DetachStatus::NotDetached
        ));

        // Parent PID mismatch reports Detached(None) without closing `fd`.
        let (_read_file, write_file) = create_ready_pipe().unwrap();
        let fd = write_file.as_raw_fd();
        let mismatch = format!("999999:{fd}");
        assert!(matches!(
            take_ready_notifier_from(Some(OsStr::new(&mismatch)), 1234),
            DetachStatus::Detached(None)
        ));
        assert!(fd_is_open(fd));
        drop(write_file);

        // Unopen descriptor with matching parent PID also reports Detached(None).
        let closed_fd = (100_000..100_100)
            .find(|&candidate| !fd_is_open(candidate))
            .expect("expected an unused high fd");
        let closed = format!("1234:{closed_fd}");
        assert!(matches!(
            take_ready_notifier_from(Some(OsStr::new(&closed)), 1234),
            DetachStatus::Detached(None)
        ));

        // Matching parent PID and open descriptor return a live ReadyNotifier.
        let (mut read_file, write_file) = create_ready_pipe().unwrap();
        let raw_fd = write_file.into_raw_fd();
        let valid = format!("1234:{raw_fd}");
        match take_ready_notifier_from(Some(OsStr::new(&valid)), 1234) {
            DetachStatus::Detached(Some(notifier)) => {
                notifier.notify_ok();
                assert_eq!(read_ready_outcome(&mut read_file).unwrap(), ReadyOutcome::Ok);
            }
            _ => panic!("expected Detached(Some(_))"),
        }
    }
}
