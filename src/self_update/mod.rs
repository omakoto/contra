use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::mpsc::TryRecvError;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use eframe::egui;

use crate::git_vcs::LfsCancelToken;
use crate::RepaintNotifier;

pub mod check;
pub mod runner;

pub use check::{
    start_startup_update_check, StartupUpdateCheck, UpdateCheckHandle, UpdateCheckOutcome,
};
pub use runner::{InAppUpdateEvent, InAppUpdateHandle, InAppUpdateResult, MAX_LOG_LINES};

pub const REPO_URL: &str = env!("CARGO_PKG_REPOSITORY");
pub const UPDATE_CLI_COMMAND: &str = "contra --update";
const COPIED_FEEDBACK_DURATION: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BuildInfo {
    pub version: &'static str,
    pub commit: Option<&'static str>,
    pub commit_timestamp: Option<i64>,
    pub dirty: bool,
}

impl BuildInfo {
    #[cfg(test)]
    pub fn short_commit(&self) -> Option<&'static str> {
        self.commit.map(short_commit)
    }

    pub fn commit_display(&self) -> Option<String> {
        self.commit.map(|sha| format_short_commit(sha, self.dirty))
    }

    pub fn version_with_commit(&self) -> String {
        match self.commit_display() {
            Some(commit) => format!("{} ({commit})", self.version),
            None => self.version.to_owned(),
        }
    }
}

pub fn short_commit(sha: &str) -> &str {
    match sha.char_indices().nth(7) {
        Some((end, _)) => &sha[..end],
        None => sha,
    }
}

pub fn format_short_commit(sha: &str, dirty: bool) -> String {
    let short = short_commit(sha);
    if dirty {
        format!("{short}-dirty")
    } else {
        short.to_owned()
    }
}

pub(crate) fn normalize_hex_commit(raw: &str, min_len: usize, max_len: usize) -> Option<String> {
    let trimmed = raw.trim();
    if (min_len..=max_len).contains(&trimmed.len())
        && trimmed.bytes().all(|b| b.is_ascii_hexdigit())
    {
        Some(trimmed.to_ascii_lowercase())
    } else {
        None
    }
}

pub fn build_info() -> BuildInfo {
    let raw_commit = option_env!("CONTRA_BUILD_COMMIT").unwrap_or("").trim();
    let commit = (!raw_commit.is_empty()).then_some(raw_commit);
    let commit_timestamp = option_env!("CONTRA_BUILD_COMMIT_TIMESTAMP")
        .and_then(|raw| raw.trim().parse::<i64>().ok());
    let dirty = option_env!("CONTRA_BUILD_DIRTY") == Some("1");
    BuildInfo {
        version: env!("CARGO_PKG_VERSION"),
        commit,
        commit_timestamp,
        dirty,
    }
}

pub fn cli_version() -> &'static str {
    static VERSION: OnceLock<String> = OnceLock::new();
    VERSION
        .get_or_init(|| build_info().version_with_commit())
        .as_str()
}

pub fn compare_url(current_commit: &str, remote_commit: &str) -> String {
    let base = REPO_URL.trim_end_matches('/').trim_end_matches(".git");
    format!("{base}/compare/{current_commit}...{remote_commit}")
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum UpdateCheckState {
    #[default]
    Idle,
    Checking,
    UpToDate {
        current_commit: String,
        remote_commit: String,
    },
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
    UnknownCurrentCommit {
        remote_commit: String,
    },
    Failed(String),
}

impl UpdateCheckState {
    fn from_outcome(outcome: UpdateCheckOutcome) -> Self {
        match outcome {
            UpdateCheckOutcome::UpToDate {
                current_commit,
                remote_commit,
            } => Self::UpToDate {
                current_commit,
                remote_commit,
            },
            UpdateCheckOutcome::LocalNewer {
                current_commit,
                remote_commit,
                current_dirty,
            } => Self::LocalNewer {
                current_commit,
                remote_commit,
                current_dirty,
            },
            UpdateCheckOutcome::UpdateAvailable {
                current_commit,
                remote_commit,
                current_dirty,
            } => Self::UpdateAvailable {
                current_commit,
                remote_commit,
                current_dirty,
            },
            UpdateCheckOutcome::UnknownCurrentCommit { remote_commit } => {
                Self::UnknownCurrentCommit { remote_commit }
            }
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum InAppUpdateState {
    #[default]
    Idle,
    Running {
        output_lines: Vec<String>,
        cancelling: bool,
    },
    Succeeded {
        output_lines: Vec<String>,
    },
    Cancelled {
        output_lines: Vec<String>,
    },
    Failed {
        message: String,
        output_lines: Vec<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TabBarUpdateBadge {
    UpdateAvailable {
        current_short: String,
        remote_short: String,
    },
    Updating,
    InstalledPendingRestart,
}

#[cfg(test)]
type TestCheckSpawner = Box<dyn FnMut(RepaintNotifier, Duration) -> UpdateCheckHandle>;

/// Owns background version-check and in-app `cargo install` tasks and exposes
/// their state to both the top tab bar and Settings -> About.
#[derive(Default)]
pub struct UpdateManager {
    check_state: UpdateCheckState,
    check_handle: Option<UpdateCheckHandle>,
    install_state: InAppUpdateState,
    install_handle: Option<InAppUpdateHandle>,
    close_blocked_warning: bool,
    copied_command_until: Option<Instant>,
    about_auto_check_done: bool,
    #[cfg(test)]
    test_check_spawner: Option<TestCheckSpawner>,
}

impl UpdateManager {
    pub fn from_startup(startup: StartupUpdateCheck) -> Self {
        let mut mgr = Self::default();
        match startup {
            StartupUpdateCheck::Disabled => {}
            StartupUpdateCheck::Cached(outcome) => {
                mgr.check_state = UpdateCheckState::from_outcome(outcome);
            }
            StartupUpdateCheck::Pending(handle) => {
                mgr.check_state = UpdateCheckState::Checking;
                mgr.check_handle = Some(handle);
            }
        }
        mgr
    }

    pub fn check_state(&self) -> &UpdateCheckState {
        &self.check_state
    }

    pub fn install_state(&self) -> &InAppUpdateState {
        &self.install_state
    }

    pub fn is_checking(&self) -> bool {
        self.check_handle.is_some()
    }

    pub fn is_updating(&self) -> bool {
        self.install_handle.is_some()
    }

    pub fn close_blocked_warning(&self) -> bool {
        self.close_blocked_warning && self.is_updating()
    }

    pub fn notify_close_blocked(&mut self) {
        if self.is_updating() {
            self.close_blocked_warning = true;
        }
    }

    pub fn mark_command_copied(&mut self, ctx: &egui::Context) {
        self.copied_command_until = Some(Instant::now() + COPIED_FEEDBACK_DURATION);
        ctx.request_repaint_after(COPIED_FEEDBACK_DURATION);
    }

    pub fn is_command_recently_copied(&mut self, ctx: &egui::Context) -> bool {
        let Some(until) = self.copied_command_until else {
            return false;
        };
        let now = Instant::now();
        if now < until {
            ctx.request_repaint_after(until.saturating_duration_since(now));
            true
        } else {
            self.copied_command_until = None;
            false
        }
    }

    pub fn tab_bar_badge(&self) -> Option<TabBarUpdateBadge> {
        match &self.install_state {
            InAppUpdateState::Running { .. } => return Some(TabBarUpdateBadge::Updating),
            InAppUpdateState::Succeeded { .. } => {
                return Some(TabBarUpdateBadge::InstalledPendingRestart);
            }
            InAppUpdateState::Idle
            | InAppUpdateState::Cancelled { .. }
            | InAppUpdateState::Failed { .. } => {}
        }
        match &self.check_state {
            UpdateCheckState::UpdateAvailable {
                current_commit,
                remote_commit,
                ..
            } => Some(TabBarUpdateBadge::UpdateAvailable {
                current_short: short_commit(current_commit).to_owned(),
                remote_short: short_commit(remote_commit).to_owned(),
            }),
            _ => None,
        }
    }

    fn begin_check(&mut self, ctx: &egui::Context, handle: UpdateCheckHandle) {
        self.check_state = UpdateCheckState::Checking;
        self.check_handle = Some(handle);
        ctx.request_repaint();
    }

    pub fn start_manual_check(&mut self, ctx: &egui::Context) {
        if self.is_checking() || self.is_updating() {
            return;
        }
        let notifier = RepaintNotifier::from_ctx(ctx.clone());
        let handle = check::spawn_update_check(notifier, check::MANUAL_CHECK_TIMEOUT);
        self.begin_check(ctx, handle);
    }

    /// Triggers at most one live update check per process when Settings -> About
    /// is shown while automatic update checks are enabled, bypassing the daily
    /// startup cache.
    pub fn maybe_start_about_auto_check(&mut self, ctx: &egui::Context, auto_check_enabled: bool) {
        if !auto_check_enabled || self.about_auto_check_done {
            return;
        }
        if self.is_updating()
            || matches!(
                self.install_state,
                InAppUpdateState::Running { .. } | InAppUpdateState::Succeeded { .. }
            )
        {
            return;
        }
        if self.is_checking() {
            self.about_auto_check_done = true;
            return;
        }
        #[cfg(test)]
        let handle = {
            let Some(spawner) = self.test_check_spawner.as_mut() else {
                return;
            };
            let notifier = RepaintNotifier::from_ctx(ctx.clone());
            spawner(notifier, check::BACKGROUND_CHECK_TIMEOUT)
        };
        #[cfg(not(test))]
        let handle = {
            let notifier = RepaintNotifier::from_ctx(ctx.clone());
            check::spawn_update_check(notifier, check::BACKGROUND_CHECK_TIMEOUT)
        };
        self.about_auto_check_done = true;
        self.begin_check(ctx, handle);
    }

    pub fn start_in_app_update(&mut self, ctx: &egui::Context) {
        if self.is_updating() {
            return;
        }
        self.check_handle = None;
        self.close_blocked_warning = false;
        self.install_state = InAppUpdateState::Running {
            output_lines: Vec::new(),
            cancelling: false,
        };
        let notifier = RepaintNotifier::from_ctx(ctx.clone());
        self.install_handle = Some(runner::spawn_in_app_update(notifier));
        ctx.request_repaint();
    }

    pub fn cancel_in_app_update(&mut self) {
        if let Some(handle) = &self.install_handle {
            handle.cancel();
            if let InAppUpdateState::Running { cancelling, .. } = &mut self.install_state {
                *cancelling = true;
            }
        }
    }

    pub fn poll(&mut self, ctx: &egui::Context) {
        let mut changed = false;

        if let Some(handle) = &self.check_handle {
            match handle.try_recv() {
                Ok(Ok(outcome)) => {
                    self.check_state = UpdateCheckState::from_outcome(outcome);
                    self.check_handle = None;
                    changed = true;
                }
                Ok(Err(err)) => {
                    self.check_state = UpdateCheckState::Failed(err);
                    self.check_handle = None;
                    changed = true;
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.check_state =
                        UpdateCheckState::Failed("Update check worker terminated unexpectedly.".into());
                    self.check_handle = None;
                    changed = true;
                }
            }
        }

        let mut finish_event: Option<InAppUpdateResult> = None;
        let mut disconnected = false;
        if let Some(handle) = &self.install_handle {
            loop {
                match handle.try_recv() {
                    Ok(InAppUpdateEvent::OutputLine(line)) => {
                        if let InAppUpdateState::Running { output_lines, .. } =
                            &mut self.install_state
                        {
                            output_lines.push(line);
                        }
                        changed = true;
                    }
                    Ok(InAppUpdateEvent::Finished(res)) => {
                        finish_event = Some(res);
                        changed = true;
                        break;
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        disconnected = true;
                        changed = true;
                        break;
                    }
                }
            }
            if let InAppUpdateState::Running { output_lines, .. } = &mut self.install_state {
                if output_lines.len() > MAX_LOG_LINES {
                    let drop_count = output_lines.len() - MAX_LOG_LINES;
                    output_lines.drain(..drop_count);
                }
            }
        }

        if let Some(res) = finish_event {
            let output_lines = match &mut self.install_state {
                InAppUpdateState::Running { output_lines, .. } => std::mem::take(output_lines),
                _ => Vec::new(),
            };
            self.install_handle = None;
            self.close_blocked_warning = false;
            self.install_state = match res {
                InAppUpdateResult::Succeeded => {
                    #[cfg(not(test))]
                    check::invalidate_cache();
                    InAppUpdateState::Succeeded { output_lines }
                }
                InAppUpdateResult::Cancelled => InAppUpdateState::Cancelled { output_lines },
                InAppUpdateResult::Failed(message) => InAppUpdateState::Failed {
                    message,
                    output_lines,
                },
            };
        } else if disconnected {
            let output_lines = match &mut self.install_state {
                InAppUpdateState::Running { output_lines, .. } => std::mem::take(output_lines),
                _ => Vec::new(),
            };
            self.install_handle = None;
            self.close_blocked_warning = false;
            self.install_state = InAppUpdateState::Failed {
                message: "Update worker terminated unexpectedly.".into(),
                output_lines,
            };
        }

        if changed {
            ctx.request_repaint();
        }
    }

    #[cfg(test)]
    pub(crate) fn set_check_state_for_test(&mut self, state: UpdateCheckState) {
        self.check_handle = None;
        self.check_state = state;
    }

    #[cfg(test)]
    pub(crate) fn set_install_state_for_test(&mut self, state: InAppUpdateState) {
        self.install_handle = None;
        self.install_state = state;
    }

    #[cfg(test)]
    pub(crate) fn set_check_spawner_for_test(
        &mut self,
        spawner: impl FnMut(RepaintNotifier, Duration) -> UpdateCheckHandle + 'static,
    ) {
        self.test_check_spawner = Some(Box::new(spawner));
    }

    #[cfg(test)]
    pub(crate) fn start_dummy_update_for_test(
        &mut self,
    ) -> std::sync::mpsc::Sender<InAppUpdateEvent> {
        let (handle, tx) = InAppUpdateHandle::dummy_pending();
        self.close_blocked_warning = false;
        self.install_state = InAppUpdateState::Running {
            output_lines: Vec::new(),
            cancelling: false,
        };
        self.install_handle = Some(handle);
        tx
    }
}

fn update_command_args() -> [&'static str; 4] {
    ["install", "--git", REPO_URL, "--locked"]
}

fn cargo_exe_name() -> &'static str {
    if cfg!(windows) {
        "cargo.exe"
    } else {
        "cargo"
    }
}

#[cfg(any(not(test), windows))]
fn contra_exe_name() -> &'static str {
    if cfg!(windows) {
        "contra.exe"
    } else {
        "contra"
    }
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn non_empty_home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("USERPROFILE")
            .filter(|v| !v.is_empty())
            .or_else(|| std::env::var_os("HOME").filter(|v| !v.is_empty()))
            .map(PathBuf::from)
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    }
}

fn absolutize_dir(dir: PathBuf) -> Option<PathBuf> {
    if dir.as_os_str().is_empty() {
        return None;
    }
    if dir.is_absolute() {
        Some(dir)
    } else {
        std::env::current_dir().ok().map(|cwd| cwd.join(dir))
    }
}

fn find_program_in_path(program: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let Some(abs_dir) = absolutize_dir(dir) else {
            continue;
        };
        let candidate = abs_dir.join(program);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

/// Resolves the `cargo` binary, falling back to the running executable's
/// directory, `$CARGO_HOME/bin`, and `~/.cargo/bin` so desktop launchers
/// (whose `PATH` omits `~/.cargo/bin`) can still run in-app updates.
fn resolve_cargo_program() -> (PathBuf, Option<PathBuf>) {
    let cargo_name = cargo_exe_name();
    if let Some(found) = find_program_in_path(cargo_name) {
        return (found, None);
    }

    let mut fallback_dirs: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            fallback_dirs.push(dir.to_path_buf());
        }
    }
    if let Some(cargo_home) = std::env::var_os("CARGO_HOME").filter(|v| !v.is_empty()) {
        if let Some(abs) = absolutize_dir(PathBuf::from(cargo_home)) {
            fallback_dirs.push(abs.join("bin"));
        }
    }
    if let Some(home) = non_empty_home_dir() {
        fallback_dirs.push(home.join(".cargo").join("bin"));
    }

    for dir in fallback_dirs {
        let candidate = dir.join(cargo_name);
        if is_executable_file(&candidate) {
            return (candidate, Some(dir));
        }
    }

    (PathBuf::from(cargo_name), None)
}

/// Returns the bin directory where `cargo install` places binaries.
#[cfg(any(not(test), windows))]
pub fn cargo_install_bin_dir() -> Option<PathBuf> {
    if let Some(root) = std::env::var_os("CARGO_INSTALL_ROOT").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(root).join("bin"));
    }
    if let Some(cargo_home) = std::env::var_os("CARGO_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(cargo_home).join("bin"));
    }
    non_empty_home_dir().map(|h| h.join(".cargo").join("bin"))
}

/// Returns `Some((running_exe, cargo_install_exe))` when the currently running
/// executable resides outside Cargo's install bin directory. Cached once so
/// in-place binary replacement on Linux does not trigger false `(deleted)`
/// mismatches or per-frame syscalls.
#[cfg(not(test))]
pub fn non_cargo_install_path_mismatch() -> Option<&'static (PathBuf, PathBuf)> {
    static MISMATCH: std::sync::OnceLock<Option<(PathBuf, PathBuf)>> = std::sync::OnceLock::new();
    MISMATCH
        .get_or_init(|| {
            let running = std::env::current_exe().ok()?;
            let install_dir = cargo_install_bin_dir()?;
            let expected = install_dir.join(contra_exe_name());
            let running_canon = running.canonicalize().unwrap_or_else(|_| running.clone());
            let expected_canon = expected.canonicalize().unwrap_or_else(|_| expected.clone());
            (running_canon != expected_canon).then_some((running, expected))
        })
        .as_ref()
}

fn neutral_cargo_working_dir() -> Option<PathBuf> {
    #[cfg(unix)]
    {
        let root = Path::new("/");
        root.is_dir().then(|| root.to_path_buf())
    }
    #[cfg(windows)]
    {
        // Prefer a user- or system-owned directory rather than a shared temp
        // directory so local users cannot plant `.cargo/config.toml` or
        // `rust-toolchain.toml` files that `cargo`/`rustup` would discover.
        ["USERPROFILE", "CARGO_HOME", "SystemRoot"]
            .into_iter()
            .filter_map(std::env::var_os)
            .filter_map(|v| absolutize_dir(PathBuf::from(v)))
            .find(|dir| dir.is_dir())
    }
    #[cfg(not(any(unix, windows)))]
    {
        None
    }
}

pub(crate) fn build_cargo_command() -> Command {
    let (program, prepend_bin_dir) = resolve_cargo_program();
    let mut cmd = Command::new(&program);
    cmd.args(update_command_args());
    // Resolve relative Cargo location overrides before switching working
    // directory so `cargo` continues targeting the directories intended at launch.
    for var in ["CARGO_HOME", "CARGO_INSTALL_ROOT", "RUSTUP_HOME"] {
        if let Some(raw) = std::env::var_os(var).filter(|v| !v.is_empty()) {
            let path = PathBuf::from(raw);
            if !path.is_absolute() {
                if let Some(abs) = absolutize_dir(path) {
                    cmd.env(var, abs);
                }
            }
        }
    }
    // Run in a non-shared, non-project directory so `rustup` and `cargo` do not
    // discover an unrelated project's or another local user's `.cargo/config.toml`
    // or `rust-toolchain.toml`, and a deleted launch cwd cannot fail spawn.
    if let Some(dir) = neutral_cargo_working_dir() {
        cmd.current_dir(dir);
    }
    if let Some(bin_dir) = prepend_bin_dir {
        let mut dirs = vec![bin_dir];
        if let Some(existing) = std::env::var_os("PATH") {
            dirs.extend(std::env::split_paths(&existing));
        }
        if let Ok(joined) = std::env::join_paths(dirs) {
            cmd.env("PATH", joined);
        }
    }
    cmd
}

pub(crate) fn format_cargo_spawn_error(err: &std::io::Error) -> String {
    if err.kind() == std::io::ErrorKind::NotFound {
        format!(
            "Failed to run `cargo` (not found in PATH). \
             Install Rust/Cargo or run `cargo install --git {REPO_URL} --locked` manually."
        )
    } else {
        format!("Failed to run `cargo`: {err}")
    }
}

fn report_spawn_error(err: &std::io::Error) {
    eprintln!("contra: {}", format_cargo_spawn_error(err));
}

#[cfg(any(test, windows))]
fn backup_exe_path(exe: &Path) -> PathBuf {
    let mut name = exe.as_os_str().to_os_string();
    name.push(".old");
    PathBuf::from(name)
}

#[cfg(windows)]
fn backup_exe_path_numbered(exe: &Path, idx: usize) -> PathBuf {
    if idx == 0 {
        return backup_exe_path(exe);
    }
    let mut name = exe.as_os_str().to_os_string();
    name.push(format!(".old.{idx}"));
    PathBuf::from(name)
}

#[cfg(windows)]
pub(crate) fn cleanup_stale_windows_exe_backups() {
    let Ok(exe_path) = std::env::current_exe() else {
        return;
    };
    for idx in 0..10 {
        let _ = std::fs::remove_file(backup_exe_path_numbered(&exe_path, idx));
    }
}

#[cfg(windows)]
pub(crate) fn prepare_windows_exe_backup() -> Result<Option<(PathBuf, PathBuf)>, String> {
    // Windows locks the image file of a running executable against overwrite or
    // deletion, but allows renaming it within the same directory.
    let Ok(exe_path) = std::env::current_exe() else {
        return Ok(None);
    };
    // Only rename `current_exe()` when it lives at Cargo's install destination;
    // running from a read-only external directory does not block `cargo install`.
    if let Some(install_dir) = cargo_install_bin_dir() {
        let expected = install_dir.join(contra_exe_name());
        let running_canon = exe_path.canonicalize().unwrap_or_else(|_| exe_path.clone());
        let expected_canon = expected.canonicalize().unwrap_or_else(|_| expected.clone());
        if running_canon != expected_canon {
            return Ok(None);
        }
    }
    let mut last_err = None;
    for idx in 0..10 {
        let backup_path = backup_exe_path_numbered(&exe_path, idx);
        let _ = std::fs::remove_file(&backup_path);
        match std::fs::rename(&exe_path, &backup_path) {
            Ok(()) => return Ok(Some((exe_path, backup_path))),
            Err(err) => last_err = Some(err),
        }
    }
    Err(format!(
        "Cannot move running executable '{}' aside before update (close other contra windows and retry): {}",
        exe_path.display(),
        last_err
            .map(|e| e.to_string())
            .unwrap_or_else(|| "unknown error".into())
    ))
}

#[cfg(windows)]
pub(crate) fn restore_windows_exe_if_missing(renamed: Option<(PathBuf, PathBuf)>) {
    if let Some((exe_path, backup_path)) = renamed {
        if !exe_path.exists() {
            if let Err(err) = std::fs::rename(&backup_path, &exe_path) {
                eprintln!(
                    "contra: warning: failed to restore {} from {}: {err}",
                    exe_path.display(),
                    backup_path.display()
                );
            }
        }
    }
}

#[cfg(any(test, not(unix)))]
fn exit_code_from_raw(success: bool, code: Option<i32>) -> ExitCode {
    if success {
        return ExitCode::SUCCESS;
    }
    match code {
        Some(c) if (1..=255).contains(&c) => ExitCode::from(c as u8),
        _ => ExitCode::FAILURE,
    }
}

/// Checks whether a newer commit is available on the remote repository and
/// prints a human-readable summary for `--check-update`.
pub(crate) fn run_check_update() -> ExitCode {
    let cancel = LfsCancelToken::new();
    match check::check_for_update_now(check::MANUAL_CHECK_TIMEOUT, &cancel) {
        Ok(outcome) => {
            print!("{}", format_cli_check_report(&build_info(), &outcome));
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("contra: update check failed: {err}");
            ExitCode::FAILURE
        }
    }
}

fn format_cli_check_report(info: &BuildInfo, outcome: &UpdateCheckOutcome) -> String {
    match outcome {
        UpdateCheckOutcome::UpToDate { .. } => {
            format!("contra {} is up to date.\n", info.version_with_commit())
        }
        UpdateCheckOutcome::LocalNewer {
            current_commit,
            remote_commit,
            current_dirty,
        } => {
            let current_label = format_short_commit(current_commit, *current_dirty);
            let remote_short = short_commit(remote_commit);
            format!(
                "contra {} ({current_label}) is newer than remote ({remote_short}); no update available.\n",
                info.version
            )
        }
        UpdateCheckOutcome::UpdateAvailable {
            current_commit,
            remote_commit,
            current_dirty,
        } => {
            let current_label = format_short_commit(current_commit, *current_dirty);
            let remote_short = short_commit(remote_commit);
            let url = compare_url(current_commit, remote_commit);
            format!(
                "A new version of contra is available: {current_label} -> {remote_short}\n\
                 Compare: {url}\n\
                 Run `{UPDATE_CLI_COMMAND}` to install the latest version.\n"
            )
        }
        UpdateCheckOutcome::UnknownCurrentCommit { remote_commit } => {
            format!(
                "contra {} (unknown build commit); latest remote commit is {}.\n\
                 Run `{UPDATE_CLI_COMMAND}` to install the latest version.\n",
                info.version,
                short_commit(remote_commit)
            )
        }
    }
}

/// Self-updates `contra` via `cargo install --git <repo> --locked`.
///
/// On Unix, replaces the current process image via `exec`.
/// On Windows, renames the running executable aside so `cargo install` can
/// replace it in place, waits for `cargo`, and restores the backup if no new
/// binary was written.
pub(crate) fn run_update() -> ExitCode {
    run_update_impl()
}

#[cfg(unix)]
fn run_update_impl() -> ExitCode {
    use std::os::unix::process::CommandExt as _;

    // Clear any cached remote SHA before replacing the process image so the
    // newly installed binary performs a fresh check on next startup.
    check::invalidate_cache();
    let err = build_cargo_command().exec();
    report_spawn_error(&err);
    ExitCode::FAILURE
}

#[cfg(windows)]
mod win_ctrl {
    type Bool = i32;
    type Dword = u32;
    const TRUE: Bool = 1;
    const CTRL_C_EVENT: Dword = 0;
    const CTRL_BREAK_EVENT: Dword = 1;

    #[link(name = "kernel32")]
    extern "system" {
        fn SetConsoleCtrlHandler(
            handler: Option<unsafe extern "system" fn(Dword) -> Bool>,
            add: Bool,
        ) -> Bool;
    }

    unsafe extern "system" fn ignore_ctrl_c(ctrl_type: Dword) -> Bool {
        if matches!(ctrl_type, CTRL_C_EVENT | CTRL_BREAK_EVENT) {
            TRUE
        } else {
            0
        }
    }

    /// Ignores `CTRL_C_EVENT` and `CTRL_BREAK_EVENT` in `contra.exe` while
    /// `cargo` runs and any renamed executable is restored, so `contra.exe` is
    /// not aborted mid-restore. (`CTRL_CLOSE_EVENT` is not handled here because
    /// Windows terminates the process as soon as the handler returns.)
    pub(super) struct IgnoreCtrlCGuard(bool);

    impl IgnoreCtrlCGuard {
        pub(super) fn install() -> Self {
            let installed = unsafe { SetConsoleCtrlHandler(Some(ignore_ctrl_c), TRUE) } != 0;
            Self(installed)
        }
    }

    impl Drop for IgnoreCtrlCGuard {
        fn drop(&mut self) {
            if self.0 {
                unsafe {
                    let _ = SetConsoleCtrlHandler(Some(ignore_ctrl_c), 0);
                }
            }
        }
    }
}

#[cfg(windows)]
fn run_update_impl() -> ExitCode {
    let renamed = match prepare_windows_exe_backup() {
        Ok(renamed) => renamed,
        Err(err) => {
            eprintln!("contra: {err}");
            return ExitCode::FAILURE;
        }
    };

    let _ctrl_c_guard = win_ctrl::IgnoreCtrlCGuard::install();
    let status_result = build_cargo_command().status();
    restore_windows_exe_if_missing(renamed);
    drop(_ctrl_c_guard);

    match status_result {
        Ok(status) => {
            if status.success() {
                check::invalidate_cache();
            }
            exit_code_from_raw(status.success(), status.code())
        }
        Err(err) => {
            report_spawn_error(&err);
            ExitCode::FAILURE
        }
    }
}

#[cfg(not(any(unix, windows)))]
fn run_update_impl() -> ExitCode {
    match build_cargo_command().status() {
        Ok(status) => {
            if status.success() {
                check::invalidate_cache();
            }
            exit_code_from_raw(status.success(), status.code())
        }
        Err(err) => {
            report_spawn_error(&err);
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_command_matches_readme_cargo_install() {
        assert_eq!(
            update_command_args(),
            [
                "install",
                "--git",
                "https://github.com/omakoto/contra",
                "--locked",
            ]
        );
    }

    #[test]
    #[cfg(unix)]
    fn build_cargo_command_uses_root_working_dir_on_unix() {
        let cmd = build_cargo_command();
        assert_eq!(cmd.get_current_dir(), Some(Path::new("/")));
    }

    #[test]
    fn backup_exe_path_appends_old_suffix_in_same_directory() {
        let p = Path::new("/home/user/.cargo/bin/contra.exe");
        assert_eq!(
            backup_exe_path(p),
            PathBuf::from("/home/user/.cargo/bin/contra.exe.old")
        );
    }

    #[test]
    fn exit_code_from_raw_clamps_out_of_range_and_preserves_valid_codes() {
        assert_eq!(exit_code_from_raw(true, Some(0)), ExitCode::SUCCESS);
        assert_eq!(exit_code_from_raw(false, Some(1)), ExitCode::from(1));
        assert_eq!(exit_code_from_raw(false, Some(101)), ExitCode::from(101));
        assert_eq!(exit_code_from_raw(false, Some(255)), ExitCode::from(255));
        assert_eq!(exit_code_from_raw(false, Some(0)), ExitCode::FAILURE);
        assert_eq!(exit_code_from_raw(false, Some(-1)), ExitCode::FAILURE);
        assert_eq!(exit_code_from_raw(false, Some(300)), ExitCode::FAILURE);
        assert_eq!(exit_code_from_raw(false, None), ExitCode::FAILURE);
    }

    #[test]
    fn build_info_formats_clean_dirty_and_unknown_versions() {
        let clean = BuildInfo {
            version: "0.9.0",
            commit: Some("ff3a86d1234567890abcdef1234567890abcdef1"),
            commit_timestamp: Some(1_700_000_000),
            dirty: false,
        };
        assert_eq!(clean.short_commit(), Some("ff3a86d"));
        assert_eq!(clean.version_with_commit(), "0.9.0 (ff3a86d)");

        let dirty = BuildInfo {
            version: "0.9.0",
            commit: Some("ff3a86d1234567890abcdef1234567890abcdef1"),
            commit_timestamp: Some(1_700_000_000),
            dirty: true,
        };
        assert_eq!(dirty.version_with_commit(), "0.9.0 (ff3a86d-dirty)");

        let unknown = BuildInfo {
            version: "0.9.0",
            commit: None,
            commit_timestamp: None,
            dirty: false,
        };
        assert_eq!(unknown.short_commit(), None);
        assert_eq!(unknown.version_with_commit(), "0.9.0");
    }

    #[test]
    fn cli_check_report_formats_all_outcomes() {
        let info = BuildInfo {
            version: "0.9.0",
            commit: Some("aa8ee851234567890abcdef1234567890abcdef1"),
            commit_timestamp: Some(1_700_000_000),
            dirty: false,
        };
        let up_to_date = format_cli_check_report(
            &info,
            &UpdateCheckOutcome::UpToDate {
                current_commit: "aa8ee851234567890abcdef1234567890abcdef1".into(),
                remote_commit: "aa8ee851234567890abcdef1234567890abcdef1".into(),
            },
        );
        assert_eq!(up_to_date, "contra 0.9.0 (aa8ee85) is up to date.\n");

        let local_newer = format_cli_check_report(
            &info,
            &UpdateCheckOutcome::LocalNewer {
                current_commit: "bb9ff961234567890abcdef1234567890abcdef1".into(),
                remote_commit: "aa8ee851234567890abcdef1234567890abcdef1".into(),
                current_dirty: true,
            },
        );
        assert_eq!(
            local_newer,
            "contra 0.9.0 (bb9ff96-dirty) is newer than remote (aa8ee85); no update available.\n"
        );

        let available = format_cli_check_report(
            &info,
            &UpdateCheckOutcome::UpdateAvailable {
                current_commit: "aa8ee851234567890abcdef1234567890abcdef1".into(),
                remote_commit: "ff3a86d1234567890abcdef1234567890abcdef1".into(),
                current_dirty: true,
            },
        );
        assert!(available.contains("aa8ee85-dirty -> ff3a86d"));
        assert!(available.contains("/compare/aa8ee851234567890abcdef1234567890abcdef1...ff3a86d1234567890abcdef1234567890abcdef1"));
        assert!(available.contains("contra --update"));

        let unknown = format_cli_check_report(
            &BuildInfo {
                version: "0.9.0",
                commit: None,
                commit_timestamp: None,
                dirty: false,
            },
            &UpdateCheckOutcome::UnknownCurrentCommit {
                remote_commit: "ff3a86d1234567890abcdef1234567890abcdef1".into(),
            },
        );
        assert!(unknown.contains("unknown build commit"));
        assert!(unknown.contains("ff3a86d"));
    }

    #[test]
    fn tab_bar_badge_prioritizes_install_state_over_check_state() {
        let mut mgr = UpdateManager::default();
        assert_eq!(mgr.tab_bar_badge(), None);

        mgr.set_check_state_for_test(UpdateCheckState::LocalNewer {
            current_commit: "bb9ff961234567890abcdef1234567890abcdef1".into(),
            remote_commit: "aa8ee851234567890abcdef1234567890abcdef1".into(),
            current_dirty: false,
        });
        assert_eq!(mgr.tab_bar_badge(), None);

        mgr.set_check_state_for_test(UpdateCheckState::UpdateAvailable {
            current_commit: "aa8ee851234567890abcdef1234567890abcdef1".into(),
            remote_commit: "ff3a86d1234567890abcdef1234567890abcdef1".into(),
            current_dirty: false,
        });
        assert_eq!(
            mgr.tab_bar_badge(),
            Some(TabBarUpdateBadge::UpdateAvailable {
                current_short: "aa8ee85".into(),
                remote_short: "ff3a86d".into(),
            })
        );

        mgr.set_install_state_for_test(InAppUpdateState::Running {
            output_lines: vec![],
            cancelling: false,
        });
        assert_eq!(mgr.tab_bar_badge(), Some(TabBarUpdateBadge::Updating));

        mgr.set_install_state_for_test(InAppUpdateState::Succeeded {
            output_lines: vec![],
        });
        assert_eq!(
            mgr.tab_bar_badge(),
            Some(TabBarUpdateBadge::InstalledPendingRestart)
        );
    }

    #[test]
    fn about_auto_check_runs_once_per_process_bypassing_startup_cache() {
        use std::cell::Cell;
        use std::rc::Rc;

        let ctx = egui::Context::default();
        let mut mgr = UpdateManager::from_startup(StartupUpdateCheck::Cached(
            UpdateCheckOutcome::UpToDate {
                current_commit: "aa8ee851234567890abcdef1234567890abcdef1".into(),
                remote_commit: "aa8ee851234567890abcdef1234567890abcdef1".into(),
            },
        ));
        let spawn_count = Rc::new(Cell::new(0usize));
        let last_tx = Rc::new(std::cell::RefCell::new(None));
        let spawn_count_clone = Rc::clone(&spawn_count);
        let last_tx_clone = Rc::clone(&last_tx);
        mgr.set_check_spawner_for_test(move |_notifier, timeout| {
            assert_eq!(timeout, check::BACKGROUND_CHECK_TIMEOUT);
            spawn_count_clone.set(spawn_count_clone.get() + 1);
            let (handle, tx) = UpdateCheckHandle::dummy_pending();
            *last_tx_clone.borrow_mut() = Some(tx);
            handle
        });

        // Disabled auto-check does not trigger and does not consume the once-per-process slot.
        mgr.maybe_start_about_auto_check(&ctx, false);
        assert_eq!(spawn_count.get(), 0);
        assert!(matches!(mgr.check_state(), UpdateCheckState::UpToDate { .. }));

        // Enabling triggers a fresh live check bypassing the cached startup outcome.
        mgr.maybe_start_about_auto_check(&ctx, true);
        assert_eq!(spawn_count.get(), 1);
        assert_eq!(mgr.check_state(), &UpdateCheckState::Checking);
        assert!(mgr.is_checking());

        // Complete the check and confirm subsequent About shows never re-trigger.
        let tx = last_tx.borrow_mut().take().unwrap();
        tx.send(Ok(UpdateCheckOutcome::UpdateAvailable {
            current_commit: "aa8ee851234567890abcdef1234567890abcdef1".into(),
            remote_commit: "ff3a86d1234567890abcdef1234567890abcdef1".into(),
            current_dirty: false,
        }))
        .unwrap();
        mgr.poll(&ctx);
        assert!(matches!(
            mgr.check_state(),
            UpdateCheckState::UpdateAvailable { .. }
        ));

        mgr.maybe_start_about_auto_check(&ctx, true);
        assert_eq!(spawn_count.get(), 1);
    }

    #[test]
    fn about_auto_check_reuses_inflight_startup_check_and_skips_active_or_finished_install() {
        use std::cell::Cell;
        use std::rc::Rc;

        let ctx = egui::Context::default();
        let (startup_handle, startup_tx) = UpdateCheckHandle::dummy_pending();
        let mut mgr = UpdateManager::from_startup(StartupUpdateCheck::Pending(startup_handle));
        let spawn_count = Rc::new(Cell::new(0usize));
        let spawn_count_clone = Rc::clone(&spawn_count);
        mgr.set_check_spawner_for_test(move |_notifier, _timeout| {
            spawn_count_clone.set(spawn_count_clone.get() + 1);
            UpdateCheckHandle::dummy_pending().0
        });

        // In-flight startup check satisfies the once-per-process About auto-check.
        mgr.maybe_start_about_auto_check(&ctx, true);
        assert_eq!(spawn_count.get(), 0);
        assert!(mgr.is_checking());

        startup_tx
            .send(Ok(UpdateCheckOutcome::UpToDate {
                current_commit: "aa8ee851234567890abcdef1234567890abcdef1".into(),
                remote_commit: "aa8ee851234567890abcdef1234567890abcdef1".into(),
            }))
            .unwrap();
        mgr.poll(&ctx);
        mgr.maybe_start_about_auto_check(&ctx, true);
        assert_eq!(spawn_count.get(), 0);

        // Active or already-installed in-app updates never trigger a background check.
        let mut updating_mgr = UpdateManager::default();
        let update_spawns = Rc::new(Cell::new(0usize));
        let update_spawns_clone = Rc::clone(&update_spawns);
        updating_mgr.set_check_spawner_for_test(move |_notifier, _timeout| {
            update_spawns_clone.set(update_spawns_clone.get() + 1);
            UpdateCheckHandle::dummy_pending().0
        });
        let _tx = updating_mgr.start_dummy_update_for_test();
        updating_mgr.maybe_start_about_auto_check(&ctx, true);
        assert_eq!(update_spawns.get(), 0);

        updating_mgr.set_install_state_for_test(InAppUpdateState::Succeeded {
            output_lines: vec![],
        });
        updating_mgr.maybe_start_about_auto_check(&ctx, true);
        assert_eq!(update_spawns.get(), 0);
    }
}
