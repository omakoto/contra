#[cfg(any(test, windows))]
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

const REPO_URL: &str = env!("CARGO_PKG_REPOSITORY");

fn update_command_args() -> [&'static str; 4] {
    ["install", "--git", REPO_URL, "--locked"]
}

fn build_cargo_command() -> Command {
    let mut cmd = Command::new("cargo");
    cmd.args(update_command_args());
    cmd
}

fn report_spawn_error(err: &std::io::Error) {
    if err.kind() == std::io::ErrorKind::NotFound {
        eprintln!(
            "contra: failed to run `cargo` (not found in PATH). \
             Install Rust/Cargo or run `cargo install --git {REPO_URL} --locked` manually."
        );
    } else {
        eprintln!("contra: failed to run `cargo`: {err}");
    }
}

#[cfg(any(test, windows))]
fn backup_exe_path(exe: &Path) -> PathBuf {
    let mut name = exe.as_os_str().to_os_string();
    name.push(".old");
    PathBuf::from(name)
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

    #[link(name = "kernel32")]
    extern "system" {
        fn SetConsoleCtrlHandler(
            handler: Option<unsafe extern "system" fn(Dword) -> Bool>,
            add: Bool,
        ) -> Bool;
    }

    unsafe extern "system" fn ignore_ctrl_c(ctrl_type: Dword) -> Bool {
        if ctrl_type == CTRL_C_EVENT {
            TRUE
        } else {
            0
        }
    }

    /// Ignores `CTRL_C_EVENT` in `contra.exe` while `cargo` runs so `cargo`
    /// handles cancellation and `contra.exe` can still restore a renamed
    /// executable before exiting.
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
    // Windows locks the image file of a running executable against overwrite or
    // deletion, but allows renaming it within the same directory. Move the
    // running binary aside before invoking `cargo install`, and restore it if
    // `cargo` does not write a replacement at `exe_path`.
    let renamed = std::env::current_exe().ok().and_then(|exe_path| {
        let backup_path = backup_exe_path(&exe_path);
        let _ = std::fs::remove_file(&backup_path);
        std::fs::rename(&exe_path, &backup_path)
            .ok()
            .map(|()| (exe_path, backup_path))
    });

    let _ctrl_c_guard = win_ctrl::IgnoreCtrlCGuard::install();
    let status_result = build_cargo_command().status();
    drop(_ctrl_c_guard);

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

    match status_result {
        Ok(status) => exit_code_from_raw(status.success(), status.code()),
        Err(err) => {
            report_spawn_error(&err);
            ExitCode::FAILURE
        }
    }
}

#[cfg(not(any(unix, windows)))]
fn run_update_impl() -> ExitCode {
    match build_cargo_command().status() {
        Ok(status) => exit_code_from_raw(status.success(), status.code()),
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
}
