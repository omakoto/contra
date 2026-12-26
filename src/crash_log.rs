//! Automatic crash-report and detached-stderr logging into the OS temp directory.
//!
//! - Installs a panic hook that captures a full backtrace (even when
//!   `RUST_BACKTRACE` is unset) and writes a private crash log to
//!   `<temp_dir>/contra-crash-<timestamp>-<pid>.log`.
//! - Provides private temp-file creation and lifecycle management for detached
//!   child `stderr` logs (`<temp_dir>/contra-stderr-<timestamp>-<pid>.log`) so
//!   non-panic fatal errors (Wayland/EGL/Mesa/X11 errors, `abort()`, or signals)
//!   are preserved on crash while clean exits leave no files behind.

use std::backtrace::Backtrace;
use std::cell::Cell;
use std::fs::{File, OpenOptions};
use std::io::{self, Write as _};
use std::panic::PanicHookInfo;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Once;
use std::time::{SystemTime, UNIX_EPOCH};

/// Internal environment variable carrying the path of the detached child's
/// `stderr` log file so the child can remove it on clean exit.
pub(crate) const STDERR_LOG_ENV: &str = "CONTRA_DETACH_STDERR_LOG";

const CRASH_PREFIX: &str = "contra-crash";
const STDERR_PREFIX: &str = "contra-stderr";
const MAX_CREATE_ATTEMPTS: u32 = 64;

static HOOK_INSTALLED: Once = Once::new();
static PANICKED: AtomicBool = AtomicBool::new(false);
static RUNTIME_CUSTOM_TITLEBAR: AtomicBool = AtomicBool::new(false);
static RUNTIME_ALT_DRAG: AtomicBool = AtomicBool::new(false);
static RUNTIME_FORCED_SOFTWARE_GL: AtomicBool = AtomicBool::new(false);
static FILE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Records startup runtime mode flags so crash reports include them without
/// locking any application state inside the panic hook.
pub(crate) fn record_runtime_flags(
    custom_titlebar: bool,
    alt_drag: bool,
    forced_software_gl: bool,
) {
    RUNTIME_CUSTOM_TITLEBAR.store(custom_titlebar, Ordering::Relaxed);
    RUNTIME_ALT_DRAG.store(alt_drag, Ordering::Relaxed);
    RUNTIME_FORCED_SOFTWARE_GL.store(forced_software_gl, Ordering::Relaxed);
}

/// Returns `true` if any thread in this process has triggered the panic hook.
pub(crate) fn has_panicked() -> bool {
    PANICKED.load(Ordering::SeqCst)
}

thread_local! {
    static IN_PANIC_HOOK: Cell<bool> = const { Cell::new(false) };
}

struct PanicHookReentrancyGuard;

impl Drop for PanicHookReentrancyGuard {
    fn drop(&mut self) {
        let _ = IN_PANIC_HOOK.try_with(|flag| flag.set(false));
    }
}

/// Installs the global panic hook once per process.
///
/// The hook delegates to the previous panic hook first (so `stderr` always
/// receives the panic message even if backtrace capture or disk I/O fails),
/// then writes a crash report with a forced backtrace to a private file in
/// `std::env::temp_dir()` and prints its path to `stderr`.
pub(crate) fn install_panic_hook() {
    HOOK_INSTALLED.call_once(|| {
        let prev_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            PANICKED.store(true, Ordering::SeqCst);
            prev_hook(info);

            // Prevent same-thread re-entrancy while also avoiding a panic on
            // `std::thread::current()` if TLS has already been torn down.
            let (tls_available, _guard) = match IN_PANIC_HOOK.try_with(|flag| {
                if flag.replace(true) {
                    None
                } else {
                    Some(PanicHookReentrancyGuard)
                }
            }) {
                Ok(Some(guard)) => (true, Some(guard)),
                Ok(None) => return,
                Err(_) => (false, None),
            };

            if let Ok(path) = write_panic_report_in(&std::env::temp_dir(), info, tls_available) {
                let _ = writeln!(io::stderr(), "contra: crash log written to {}", path.display());
            }
        }));
    });
}

/// Creates a new private temp file for capturing a detached child's `stderr`.
pub(crate) fn create_stderr_log_file() -> io::Result<(PathBuf, File)> {
    let ts = format_filename_timestamp(current_unix_secs());
    create_private_temp_file_in(
        &std::env::temp_dir(),
        STDERR_PREFIX,
        &ts,
        std::process::id(),
    )
}

/// Manages a detached child's inherited `stderr` log path so clean exits delete
/// the temp file while crashes leave it behind for inspection.
pub(crate) struct DetachedStderrLog {
    path: Option<PathBuf>,
}

impl DetachedStderrLog {
    /// Reads and immediately removes [`STDERR_LOG_ENV`] from the environment.
    ///
    /// Must be called near the start of `main()` before spawning any threads so
    /// child processes (`git`, external editors) never inherit the internal
    /// variable. Only adopts the path when `is_detached_child` is true and the
    /// path passes ownership/location validation.
    pub(crate) fn take_from_env(is_detached_child: bool) -> Self {
        let raw = std::env::var_os(STDERR_LOG_ENV);
        if raw.is_some() {
            std::env::remove_var(STDERR_LOG_ENV);
        }
        if !is_detached_child {
            return Self { path: None };
        }
        let Some(raw) = raw.filter(|v| !v.is_empty()) else {
            return Self { path: None };
        };
        let path = PathBuf::from(raw);
        let temp_dir = std::env::temp_dir();
        if !is_valid_stderr_log_path(&path, &temp_dir) {
            return Self { path: None };
        }
        #[cfg(unix)]
        if !stderr_fd_matches_path(&path) {
            return Self { path: None };
        }
        Self { path: Some(path) }
    }

    /// Removes the `stderr` log file on a clean exit unless a panic occurred in
    /// any thread during the session.
    pub(crate) fn cleanup_on_clean_exit(&mut self) {
        self.cleanup_on_clean_exit_with(has_panicked());
    }

    fn cleanup_on_clean_exit_with(&mut self, panicked: bool) {
        if panicked {
            return;
        }
        if let Some(path) = self.path.take() {
            let _ = std::fs::remove_file(path);
        }
    }

    /// Removes the `stderr` log file if it is empty (0 bytes) and no panic
    /// occurred, preserving non-empty diagnostics when startup fails.
    pub(crate) fn cleanup_if_empty(&mut self) {
        self.cleanup_if_empty_with(has_panicked());
    }

    fn cleanup_if_empty_with(&mut self, panicked: bool) {
        if panicked {
            return;
        }
        if let Some(path) = self.path.take() {
            let _ = keep_or_remove_empty_stderr_log(&path);
        }
    }
}

/// Inspects a detached child's `stderr` log file after a failed startup or
/// error exit: removes regular files that are empty (0 bytes) and returns
/// `false`, or preserves non-empty regular files and returns `true`.
pub(crate) fn keep_or_remove_empty_stderr_log(path: &Path) -> bool {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_file() && meta.len() > 0 => true,
        Ok(meta) if meta.file_type().is_file() => {
            let _ = std::fs::remove_file(path);
            false
        }
        _ => false,
    }
}

fn write_panic_report_in(
    dir: &Path,
    info: &PanicHookInfo<'_>,
    tls_available: bool,
) -> io::Result<PathBuf> {
    let now_secs = current_unix_secs();
    let filename_ts = format_filename_timestamp(now_secs);
    let human_ts = format_human_timestamp(now_secs);
    let pid = std::process::id();
    let thread_name_owned;
    let thread_name = if tls_available {
        thread_name_owned = std::thread::current().name().map(str::to_owned);
        thread_name_owned.as_deref().unwrap_or("<unnamed>")
    } else {
        "<tls-destroyed>"
    };
    let payload = panic_payload_message(info);
    let location = info
        .location()
        .map(|loc| format!("{}:{}:{}", loc.file(), loc.line(), loc.column()))
        .unwrap_or_else(|| "<unknown>".to_owned());
    let backtrace = Backtrace::force_capture();

    let report = format_panic_report(
        &human_ts,
        crate::self_update::cli_version(),
        pid,
        thread_name,
        &location,
        payload,
        &backtrace.to_string(),
    );

    let (path, mut file) = create_private_temp_file_in(dir, CRASH_PREFIX, &filename_ts, pid)?;
    file.write_all(report.as_bytes())?;
    file.flush()?;
    Ok(path)
}

fn panic_payload_message<'a>(info: &'a PanicHookInfo<'_>) -> &'a str {
    if let Some(s) = info.payload().downcast_ref::<&str>() {
        s
    } else if let Some(s) = info.payload().downcast_ref::<String>() {
        s.as_str()
    } else {
        "<non-string panic payload>"
    }
}

fn format_panic_report(
    timestamp_utc: &str,
    version: &str,
    pid: u32,
    thread_name: &str,
    location: &str,
    message: &str,
    backtrace: &str,
) -> String {
    use std::fmt::Write as _;

    let mut out = String::with_capacity(1024 + backtrace.len());
    let _ = writeln!(out, "contra crash report");
    let _ = writeln!(out, "timestamp: {timestamp_utc}");
    let _ = writeln!(out, "version: {version}");
    let _ = writeln!(
        out,
        "platform: {}/{} (pid {pid}, thread {thread_name:?})",
        std::env::consts::OS,
        std::env::consts::ARCH,
    );
    let _ = writeln!(
        out,
        "runtime: custom_titlebar={} alt_drag={} forced_software_gl={}",
        RUNTIME_CUSTOM_TITLEBAR.load(Ordering::Relaxed),
        RUNTIME_ALT_DRAG.load(Ordering::Relaxed),
        RUNTIME_FORCED_SOFTWARE_GL.load(Ordering::Relaxed),
    );
    for key in [
        "CONTRA_BACKEND",
        "CONTRA_ALT_DRAG",
        "WAYLAND_DISPLAY",
        "DISPLAY",
        "XDG_SESSION_TYPE",
        "WSL_DISTRO_NAME",
        "LIBGL_ALWAYS_SOFTWARE",
    ] {
        if let Some(val) = std::env::var_os(key) {
            let _ = writeln!(out, "env.{key}: {}", val.to_string_lossy());
        }
    }
    let _ = writeln!(out, "location: {location}");
    let _ = writeln!(out, "message: {message}");
    let _ = writeln!(out);
    let _ = writeln!(out, "backtrace:");
    let _ = writeln!(out, "{backtrace}");
    out
}

fn create_private_temp_file_in(
    dir: &Path,
    prefix: &str,
    filename_ts: &str,
    pid: u32,
) -> io::Result<(PathBuf, File)> {
    let mut last_err = None;
    for attempt in 0..MAX_CREATE_ATTEMPTS {
        let seq = FILE_SEQ.fetch_add(1, Ordering::Relaxed);
        let file_name = if attempt == 0 && seq == 0 {
            format!("{prefix}-{filename_ts}-{pid}.log")
        } else {
            format!("{prefix}-{filename_ts}-{pid}-{seq}.log")
        };
        let path = dir.join(file_name);
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(0o600);
        }
        match opts.open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                last_err = Some(err);
                continue;
            }
            Err(err) => return Err(err),
        }
    }
    Err(last_err.unwrap_or_else(|| {
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            "failed to allocate unique temp log filename",
        )
    }))
}

/// Validates that `path` is a direct child of `temp_dir` matching
/// `contra-stderr-*.log` with no path traversal components relative to `temp_dir`.
fn is_valid_stderr_log_path(path: &Path, temp_dir: &Path) -> bool {
    let Ok(rel) = path.strip_prefix(temp_dir) else {
        return false;
    };
    let mut comps = rel.components();
    let Some(Component::Normal(name)) = comps.next() else {
        return false;
    };
    if comps.next().is_some() {
        return false;
    }
    name.to_str()
        .is_some_and(|s| s.starts_with("contra-stderr-") && s.ends_with(".log"))
}

#[cfg(unix)]
fn stderr_fd_matches_path(path: &Path) -> bool {
    use std::mem::ManuallyDrop;
    use std::os::fd::FromRawFd as _;
    use std::os::unix::fs::MetadataExt as _;

    let Ok(path_meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if !path_meta.file_type().is_file() {
        return false;
    }
    // SAFETY: Wrap fd 2 (stderr) in `ManuallyDrop` so querying `fstat` never
    // takes ownership of or closes stderr.
    let stderr_file = ManuallyDrop::new(unsafe { File::from_raw_fd(2) });
    let Ok(fd_meta) = stderr_file.metadata() else {
        return false;
    };
    fd_meta.dev() == path_meta.dev() && fd_meta.ino() == path_meta.ino()
}

fn current_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Converts Unix epoch seconds into `(year, month, day, hour, minute, second)`
/// in UTC using Howard Hinnant's Gregorian `civil_from_days` algorithm.
fn unix_secs_to_utc(secs: u64) -> (i64, u32, u32, u32, u32, u32) {
    let days = (secs / 86_400) as i64;
    let rem = (secs % 86_400) as u32;
    let hour = rem / 3_600;
    let min = (rem % 3_600) / 60;
    let sec = rem % 60;

    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    (year, m as u32, d as u32, hour, min, sec)
}

fn format_filename_timestamp(secs: u64) -> String {
    let (y, m, d, hh, mm, ss) = unix_secs_to_utc(secs);
    format!("{y:04}{m:02}{d:02}-{hh:02}{mm:02}{ss:02}Z")
}

fn format_human_timestamp(secs: u64) -> String {
    let (y, m, d, hh, mm, ss) = unix_secs_to_utc(secs);
    format!("{y:04}-{m:02}-{d:02} {hh:02}:{mm:02}:{ss:02} UTC")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utc_timestamp_formatting_handles_epoch_leap_day_and_year_end() {
        assert_eq!(unix_secs_to_utc(0), (1970, 1, 1, 0, 0, 0));
        assert_eq!(format_filename_timestamp(0), "19700101-000000Z");
        assert_eq!(format_human_timestamp(0), "1970-01-01 00:00:00 UTC");

        // 2024-02-29 12:34:56 UTC (leap day)
        assert_eq!(unix_secs_to_utc(1_709_210_096), (2024, 2, 29, 12, 34, 56));
        assert_eq!(
            format_filename_timestamp(1_709_210_096),
            "20240229-123456Z"
        );
        assert_eq!(
            format_human_timestamp(1_709_210_096),
            "2024-02-29 12:34:56 UTC"
        );

        // 2025-12-31 23:59:59 UTC
        assert_eq!(unix_secs_to_utc(1_767_225_599), (2025, 12, 31, 23, 59, 59));
    }

    #[test]
    fn create_private_temp_file_allocates_unique_private_files() {
        let dir = tempfile::tempdir().unwrap();
        let (p1, f1) =
            create_private_temp_file_in(dir.path(), CRASH_PREFIX, "20261226-120000Z", 4242)
                .unwrap();
        let (p2, f2) =
            create_private_temp_file_in(dir.path(), CRASH_PREFIX, "20261226-120000Z", 4242)
                .unwrap();
        assert_ne!(p1, p2);
        assert!(p1.exists() && p2.exists());
        assert!(p1
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("contra-crash-20261226-120000Z-4242"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode1 = f1.metadata().unwrap().permissions().mode() & 0o777;
            let mode2 = f2.metadata().unwrap().permissions().mode() & 0o777;
            assert_eq!(mode1, 0o600);
            assert_eq!(mode2, 0o600);
        }
        #[cfg(not(unix))]
        let _ = (f1, f2);
    }

    #[test]
    fn valid_stderr_log_path_rejects_outside_temp_dir_and_traversal() {
        let tmp = tempfile::tempdir().unwrap();
        let good = tmp.path().join("contra-stderr-20261226-120000Z-1234.log");
        assert!(is_valid_stderr_log_path(&good, tmp.path()));

        let wrong_prefix = tmp.path().join("other-20261226-120000Z-1234.log");
        assert!(!is_valid_stderr_log_path(&wrong_prefix, tmp.path()));

        let wrong_ext = tmp.path().join("contra-stderr-20261226-120000Z-1234.txt");
        assert!(!is_valid_stderr_log_path(&wrong_ext, tmp.path()));

        let nested = tmp
            .path()
            .join("sub")
            .join("contra-stderr-20261226-120000Z-1234.log");
        assert!(!is_valid_stderr_log_path(&nested, tmp.path()));

        let traversal = tmp
            .path()
            .join("..")
            .join("contra-stderr-20261226-120000Z-1234.log");
        assert!(!is_valid_stderr_log_path(&traversal, tmp.path()));

        let trailing_sep = PathBuf::from(format!(
            "{}{}",
            tmp.path().display(),
            std::path::MAIN_SEPARATOR
        ));
        assert!(is_valid_stderr_log_path(&good, &trailing_sep));

        // A `temp_dir` that itself contains `..` still accepts its own direct children.
        let unnormalized_tmp = tmp.path().join("sub").join("..").join("tmp_like");
        let under_unnormalized =
            unnormalized_tmp.join("contra-stderr-20261226-120000Z-1234.log");
        assert!(is_valid_stderr_log_path(
            &under_unnormalized,
            &unnormalized_tmp
        ));
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_are_rejected_by_stderr_helpers() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("target.log");
        File::create(&target).unwrap();
        let link = tmp.path().join("contra-stderr-link.log");
        symlink(&target, &link).unwrap();

        assert!(!keep_or_remove_empty_stderr_log(&link));
        assert!(
            std::fs::symlink_metadata(&link).is_ok(),
            "symlink itself must not be removed"
        );
        assert!(target.exists(), "symlink target must not be removed");

        assert!(!stderr_fd_matches_path(&target));
        assert!(!stderr_fd_matches_path(&link));
    }

    #[test]
    fn detached_stderr_log_cleanup_respects_panic_flag_and_file_content() {
        let tmp = tempfile::tempdir().unwrap();

        // Clean exit without panic deletes the stderr log even if non-empty.
        let clean = tmp.path().join("contra-stderr-clean.log");
        std::fs::write(&clean, "mesa warning\n").unwrap();
        let mut guard = DetachedStderrLog {
            path: Some(clean.clone()),
        };
        guard.cleanup_on_clean_exit_with(false);
        assert!(!clean.exists());

        // Clean exit after a background thread panic preserves the stderr log.
        let after_panic = tmp.path().join("contra-stderr-panic.log");
        std::fs::write(&after_panic, "thread panicked\n").unwrap();
        let mut guard = DetachedStderrLog {
            path: Some(after_panic.clone()),
        };
        guard.cleanup_on_clean_exit_with(true);
        assert!(after_panic.exists());

        // `cleanup_if_empty` deletes empty files on error without panic, keeps non-empty.
        let empty = tmp.path().join("contra-stderr-empty2.log");
        File::create(&empty).unwrap();
        let mut guard = DetachedStderrLog {
            path: Some(empty.clone()),
        };
        guard.cleanup_if_empty_with(false);
        assert!(!empty.exists());

        let non_empty = tmp.path().join("contra-stderr-nonempty.log");
        std::fs::write(&non_empty, "egl error\n").unwrap();
        let mut guard = DetachedStderrLog {
            path: Some(non_empty.clone()),
        };
        guard.cleanup_if_empty_with(false);
        assert!(non_empty.exists());
    }

    #[test]
    fn keep_or_remove_empty_stderr_log_removes_empty_and_keeps_non_empty() {
        let tmp = tempfile::tempdir().unwrap();

        let empty = tmp.path().join("contra-stderr-empty.log");
        File::create(&empty).unwrap();
        assert!(!keep_or_remove_empty_stderr_log(&empty));
        assert!(!empty.exists(), "empty stderr log must be removed");

        let populated = tmp.path().join("contra-stderr-populated.log");
        std::fs::write(&populated, "wayland protocol error\n").unwrap();
        assert!(keep_or_remove_empty_stderr_log(&populated));
        assert!(populated.exists(), "non-empty stderr log must be preserved");
    }

    #[test]
    fn format_panic_report_includes_metadata_location_message_and_backtrace() {
        let report = format_panic_report(
            "2026-12-26 20:00:00 UTC",
            "0.9.3 (abcdef0)",
            9876,
            "main",
            "src/app/detached.rs:123:45",
            "index out of bounds",
            "   0: contra::app::detached::test_frame",
        );
        assert!(report.contains("timestamp: 2026-12-26 20:00:00 UTC"));
        assert!(report.contains("version: 0.9.3 (abcdef0)"));
        assert!(report.contains("pid 9876"));
        assert!(report.contains("thread \"main\""));
        assert!(report.contains("location: src/app/detached.rs:123:45"));
        assert!(report.contains("message: index out of bounds"));
        assert!(report.contains("0: contra::app::detached::test_frame"));
    }
}
