use std::env;
use std::ffi::OsString;
use std::path::Path;
#[cfg(any(test, target_os = "windows"))]
use std::path::PathBuf;
use std::process::{Command, Stdio};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExternalEditorConfig {
    pub use_default_system_editor: bool,
    pub command: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum LaunchPlan {
    SystemDefault,
    Command(OsString, Vec<OsString>),
}

/// Opens `path` (a file or directory) with the operating system's default
/// application (`xdg-open` on Linux/other Unix, `open` on macOS, `ShellExecuteW`
/// on Windows).
pub fn open_with_system_default(path: &Path) -> Result<(), String> {
    #[cfg(test)]
    {
        test_hook::try_intercept(path).unwrap_or_else(|| {
            panic!(
                "open_with_system_default({}) called in test without install_system_default_test_hook",
                path.display()
            )
        })
    }
    #[cfg(all(not(test), target_os = "windows"))]
    {
        open_with_shell_execute(path)
    }
    #[cfg(all(not(test), not(target_os = "windows")))]
    {
        let (program, args) = system_default_command(path);
        spawn_detached_launcher(&program, &args)
    }
}

fn shared_process_reaper_tx() -> &'static std::sync::mpsc::Sender<std::process::Child> {
    use std::sync::{mpsc, OnceLock};
    use std::time::Duration;
    static TX: OnceLock<mpsc::Sender<std::process::Child>> = OnceLock::new();
    TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<std::process::Child>();
        let _ = std::thread::Builder::new()
            .name("external-launcher-reaper".into())
            .spawn(move || {
                let mut children: Vec<std::process::Child> = Vec::new();
                loop {
                    if children.is_empty() {
                        match rx.recv() {
                            Ok(child) => children.push(child),
                            Err(_) => break,
                        }
                    } else {
                        match rx.recv_timeout(Duration::from_millis(250)) {
                            Ok(child) => children.push(child),
                            Err(mpsc::RecvTimeoutError::Timeout) => {}
                            Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        }
                    }
                    while let Ok(child) = rx.try_recv() {
                        children.push(child);
                    }
                    children.retain_mut(|child| !matches!(child.try_wait(), Ok(Some(_)) | Err(_)));
                }
            });
        tx
    })
}

fn spawn_detached_launcher(program: &OsString, args: &[OsString]) -> Result<(), String> {
    let mut cmd = Command::new(program);
    crate::clear_inherited_gl_fallback(&mut cmd);
    crate::git_vcs::configure_isolated_process_group(&mut cmd);
    let child = cmd
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|err| format!("Failed to launch '{}': {err}", program.to_string_lossy()))?;
    // Hand off the child to a single shared reaper thread so short-lived launchers
    // (such as xdg-open or code) never become zombies without spawning 1 thread/child.
    let _ = shared_process_reaper_tx().send(child);
    Ok(())
}

impl ExternalEditorConfig {
    pub fn open_file(&self, path: &Path, line_one_based: usize) -> Result<(), String> {
        match self.resolve_plan(path, line_one_based)? {
            LaunchPlan::SystemDefault => {
                #[cfg(target_os = "windows")]
                {
                    let prepared = prepare_windows_system_default_file(path)?;
                    // Verify the file exists before `ShellExecuteW` so Windows'
                    // `PathResolve` cannot resolve an extensionless missing path
                    // (e.g. `Makefile`) to a sibling executable (`Makefile.exe`).
                    if !std::fs::metadata(&prepared).is_ok_and(|m| m.is_file()) {
                        return Err(format!(
                            "Refusing to open '{}' with the default system application because it does not exist as a regular file.",
                            path.display()
                        ));
                    }
                    open_with_system_default(&prepared)
                }
                #[cfg(not(target_os = "windows"))]
                {
                    open_with_system_default(path)
                }
            }
            LaunchPlan::Command(program, args) => spawn_detached_launcher(&program, &args),
        }
    }

    fn resolve_plan(&self, path: &Path, line_one_based: usize) -> Result<LaunchPlan, String> {
        let visual = env::var("VISUAL").ok();
        let editor = env::var("EDITOR").ok();
        self.resolve_plan_with_env(
            path,
            line_one_based,
            visual.as_deref(),
            editor.as_deref(),
        )
    }

    fn resolve_plan_with_env(
        &self,
        path: &Path,
        line_one_based: usize,
        visual: Option<&str>,
        editor: Option<&str>,
    ) -> Result<LaunchPlan, String> {
        if self.use_default_system_editor {
            return Ok(LaunchPlan::SystemDefault);
        }
        let configured = self.command.trim();
        if !configured.is_empty() {
            let (prog, args) = build_custom_command(configured, path, line_one_based)?;
            if is_terminal_only_command(&prog, &args) {
                let name = prog.to_string_lossy();
                return Err(format!(
                    "'{name}' is a terminal editor and cannot run without a terminal; wrap it in a terminal command (e.g. xterm -e {name} {{file}}) or enable 'Use default system editor'."
                ));
            }
            return Ok(LaunchPlan::Command(prog, args));
        }

        // Check `$VISUAL` before `$EDITOR` per Unix convention. Because commands are
        // spawned without a controlling TTY, fall back to the desktop system opener
        // when only terminal-bound editors (such as `vim` or `nano`) are configured.
        let mut saw_terminal_env = false;
        for candidate in [visual, editor].into_iter().flatten() {
            let trimmed = candidate.trim();
            if trimmed.is_empty() {
                continue;
            }
            let (prog, args) = build_custom_command(trimmed, path, line_one_based)?;
            if is_terminal_only_command(&prog, &args) {
                saw_terminal_env = true;
                continue;
            }
            return Ok(LaunchPlan::Command(prog, args));
        }
        if saw_terminal_env {
            return Ok(LaunchPlan::SystemDefault);
        }
        Err(
            "No external editor command configured (set one in Settings -> Editor, $VISUAL, or $EDITOR)."
                .into(),
        )
    }
}

/// Returns `true` when `program` (with `args`) is a known terminal-bound TUI/line
/// editor that cannot display a window when spawned with `Stdio::null()`.
fn is_terminal_only_command(program: &OsString, args: &[OsString]) -> bool {
    let Some(raw_name) = Path::new(program).file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let lower = raw_name.to_ascii_lowercase();
    let base = lower.strip_suffix(".exe").unwrap_or(&lower);
    if matches!(
        base,
        "vi" | "vim"
            | "vimx"
            | "nvim"
            | "vim.basic"
            | "vim.tiny"
            | "vim.nox"
            | "rvim"
            | "rview"
            | "view"
            | "nano"
            | "rnano"
            | "pico"
            | "joe"
            | "jmacs"
            | "jstar"
            | "rjoe"
            | "jpico"
            | "micro"
            | "hx"
            | "helix"
            | "kak"
            | "ne"
            | "mg"
            | "ed"
            | "red"
            | "ex"
            | "jed"
            | "le"
            | "tilde"
            | "amp"
            | "vis"
    ) {
        return true;
    }
    if matches!(base, "emacs" | "emacsclient") {
        return args.iter().any(|a| {
            a.to_str()
                .is_some_and(|s| matches!(s, "-nw" | "-t" | "--tty" | "--no-window-system"))
        });
    }
    false
}

#[cfg(unix)]
fn safe_unix_path_arg(path: &Path) -> OsString {
    use std::os::unix::ffi::OsStrExt;
    // Prefix relative paths starting with '-' or '+', or containing ':' before the
    // first '/', with "./" so launchers like `xdg-open` and editors cannot
    // misinterpret the filename as a CLI flag, Ex command/line option, or URI scheme.
    if path.is_relative() {
        let bytes = path.as_os_str().as_bytes();
        let first_segment = bytes.split(|&b| b == b'/').next().unwrap_or(bytes);
        if matches!(bytes.first(), Some(b'-' | b'+')) || first_segment.contains(&b':') {
            return Path::new(".").join(path).into_os_string();
        }
    }
    path.as_os_str().to_os_string()
}

#[cfg(any(test, not(unix)))]
fn safe_non_unix_path_arg(path: &Path) -> OsString {
    // Prefix relative paths starting with '-' or '+' with a leading current-directory
    // component so editors cannot treat them as CLI flags, Ex commands, or line options.
    if path.is_relative() && path.as_os_str().to_string_lossy().starts_with(['-', '+']) {
        return Path::new(".").join(path).into_os_string();
    }
    path.as_os_str().to_os_string()
}

fn safe_path_arg(path: &Path) -> OsString {
    #[cfg(unix)]
    {
        safe_unix_path_arg(path)
    }
    #[cfg(not(unix))]
    {
        safe_non_unix_path_arg(path)
    }
}

#[cfg(any(test, target_os = "windows"))]
const WINDOWS_EXECUTABLE_EXTENSIONS: &[&str] = &[
    "exe",
    "bat",
    "cmd",
    "com",
    "ps1",
    "vbs",
    "vbe",
    "js",
    "jse",
    "ws",
    "wsc",
    "wsf",
    "wsh",
    "msi",
    "msp",
    "msc",
    "scr",
    "pif",
    "lnk",
    "cpl",
    "chm",
    "hta",
    "inf",
    "jar",
    "jnlp",
    "reg",
    "scf",
    "url",
    "application",
    "appref-ms",
];

/// Returns `true` if `path` ends with a Windows executable or script extension
/// (case-insensitive, ignoring trailing dots/spaces that Win32 strips).
#[cfg(any(test, target_os = "windows"))]
fn is_windows_executable_extension(path: &Path) -> bool {
    let Some(name) = path.file_name() else {
        return false;
    };
    let lossy = name.to_string_lossy();
    let trimmed = lossy.trim_end_matches(['.', ' ']);
    // Split on the last `.` so stemless dotfiles such as `.exe` or `.bat` match
    // Windows' `PathFindExtensionW` / `ShellExecuteW` semantics.
    let Some((_, ext)) = trimmed.rsplit_once('.') else {
        return false;
    };
    WINDOWS_EXECUTABLE_EXTENSIONS
        .iter()
        .any(|blocked| ext.eq_ignore_ascii_case(blocked))
}

/// Validates and absolutizes a file path before handing it to Windows `ShellExecuteW`.
#[cfg(any(test, target_os = "windows"))]
fn prepare_windows_system_default_file(path: &Path) -> Result<PathBuf, String> {
    // Absolutize and lexically normalize before inspecting the final component so
    // `ShellExecuteW` cannot resolve bare names against PATH/App Paths or hide an
    // extension or ADS behind trailing `..` segments (e.g. `payload.exe\x\..`).
    let resolved = if path.is_relative() {
        std::path::absolute(path)
            .map_err(|err| format!("Failed to resolve path '{}': {err}", path.display()))?
    } else {
        path.to_path_buf()
    };
    let normalized = crate::normalize_path(&resolved, None);
    let mut has_parent_dir = false;
    let mut has_embedded_sep = false;
    for component in normalized.components() {
        match component {
            std::path::Component::ParentDir => has_parent_dir = true,
            std::path::Component::Normal(seg) => {
                // Reject embedded slashes/backslashes (for instance `/` inside
                // Windows verbatim `\\?\` paths where `Path::components` only splits
                // on `\`) so traversal or trailing separators cannot slip past checks.
                let text = seg.to_string_lossy();
                if text.contains('/') || text.contains('\\') {
                    has_embedded_sep = true;
                }
            }
            _ => {}
        }
    }
    if has_embedded_sep {
        return Err(format!(
            "Refusing to open '{}' with the default system application because a path component contains a separator.",
            path.display()
        ));
    }
    let Some(file_name) = normalized.file_name() else {
        return Err(format!(
            "Refusing to open '{}' with the default system application because it does not name a file.",
            path.display()
        ));
    };
    let file_name_lossy = file_name.to_string_lossy();
    if file_name_lossy.trim_end_matches(['.', ' ']).is_empty() {
        return Err(format!(
            "Refusing to open '{}' with the default system application because it does not name a file.",
            path.display()
        ));
    }
    if has_parent_dir {
        return Err(format!(
            "Refusing to open '{}' with the default system application because its path contains unresolved parent traversal.",
            path.display()
        ));
    }
    // Reject `:` in the final component because `:` is illegal in normal Windows
    // filenames and names an NTFS alternate data stream (e.g. `foo.exe::$DATA`),
    // which would otherwise hide the base file's extension from extension checks.
    if file_name_lossy.contains(':') {
        return Err(format!(
            "Refusing to open '{}' with the default system application because it references an alternate data stream; configure an explicit editor in Settings -> Editor.",
            path.display()
        ));
    }
    // Reject executable and script extensions because ShellExecuteW's "open" verb
    // executes them rather than opening them in a text editor.
    if is_windows_executable_extension(&normalized) {
        return Err(format!(
            "Refusing to open '{}' with the default system application because its extension may be executed; configure an explicit editor in Settings -> Editor.",
            path.display()
        ));
    }
    Ok(normalized)
}

#[cfg(all(not(test), target_os = "windows"))]
fn open_with_shell_execute(path: &Path) -> Result<(), String> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::{null, null_mut};

    #[link(name = "shell32")]
    extern "system" {
        fn ShellExecuteW(
            hwnd: *mut std::ffi::c_void,
            lp_operation: *const u16,
            lp_file: *const u16,
            lp_parameters: *const u16,
            lp_directory: *const u16,
            n_show_cmd: i32,
        ) -> isize;
    }

    const SW_SHOWNORMAL: i32 = 1;
    // Invoke ShellExecuteW directly instead of a shell command so metacharacters
    // such as `&` or `|` in filenames are never interpreted by a command shell.
    if path.as_os_str().encode_wide().any(|u| u == 0) {
        return Err(format!(
            "Refusing to open path containing NUL character: {}",
            path.display()
        ));
    }
    let to_wide = |s: &OsStr| -> Vec<u16> { s.encode_wide().chain(std::iter::once(0)).collect() };
    let op = to_wide(OsStr::new("open"));
    let file = to_wide(path.as_os_str());
    let rc = unsafe {
        ShellExecuteW(
            null_mut(),
            op.as_ptr(),
            file.as_ptr(),
            null(),
            null(),
            SW_SHOWNORMAL,
        )
    };
    if rc > 32 {
        Ok(())
    } else {
        Err(format!(
            "Failed to open '{}' with system default application (ShellExecuteW error {rc})",
            path.display()
        ))
    }
}

#[cfg(not(target_os = "windows"))]
fn system_default_command(path: &Path) -> (OsString, Vec<OsString>) {
    #[cfg(target_os = "macos")]
    {
        (OsString::from("open"), vec![safe_unix_path_arg(path)])
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        (OsString::from("xdg-open"), vec![safe_unix_path_arg(path)])
    }
}

fn expand_command_token(
    tok: &str,
    safe_file: &OsString,
    line_str: &str,
) -> (OsString, bool) {
    let mut out = OsString::with_capacity(tok.len() + safe_file.len());
    let mut rest = tok;
    let mut saw_file = false;
    while !rest.is_empty() {
        let next_file = rest.find("{file}");
        let next_line = rest.find("{line}");
        match (next_file, next_line) {
            (Some(fi), Some(li)) if fi <= li => {
                out.push(&rest[..fi]);
                out.push(safe_file);
                saw_file = true;
                rest = &rest[fi + "{file}".len()..];
            }
            (Some(fi), None) => {
                out.push(&rest[..fi]);
                out.push(safe_file);
                saw_file = true;
                rest = &rest[fi + "{file}".len()..];
            }
            (_, Some(li)) => {
                out.push(&rest[..li]);
                out.push(line_str);
                rest = &rest[li + "{line}".len()..];
            }
            (None, None) => {
                out.push(rest);
                break;
            }
        }
    }
    (out, saw_file)
}

fn build_custom_command(
    cmd_line: &str,
    path: &Path,
    line_one_based: usize,
) -> Result<(OsString, Vec<OsString>), String> {
    let tokens = split_command_line(cmd_line)?;
    let Some((prog_raw, arg_tokens)) = tokens.split_first() else {
        return Err("External editor command is empty.".into());
    };
    if prog_raw.is_empty() {
        return Err("External editor command is empty.".into());
    }
    let safe_file = safe_path_arg(path);
    let line_str = line_one_based.max(1).to_string();
    let mut saw_file_placeholder = false;
    let mut args = Vec::with_capacity(arg_tokens.len() + 1);
    for tok in arg_tokens {
        if tok == "{file}" {
            saw_file_placeholder = true;
            args.push(safe_file.clone());
        } else if tok.contains("{file}") || tok.contains("{line}") {
            let (expanded, had_file) = expand_command_token(tok, &safe_file, &line_str);
            saw_file_placeholder |= had_file;
            args.push(expanded);
        } else {
            args.push(OsString::from(tok));
        }
    }
    if !saw_file_placeholder {
        args.push(safe_file);
    }
    Ok((OsString::from(prog_raw), args))
}

fn split_command_line(input: &str) -> Result<Vec<String>, String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut quote: Option<char> = None;
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        match quote {
            Some('\'') => {
                if ch == '\'' {
                    quote = None;
                } else {
                    current.push(ch);
                }
            }
            Some('"') => {
                if ch == '"' {
                    quote = None;
                } else if ch == '\\' {
                    if let Some(&next) = chars.peek() {
                        #[cfg(windows)]
                        let is_escaped = next == '"';
                        #[cfg(not(windows))]
                        let is_escaped = matches!(next, '"' | '\\' | '$' | '`');
                        if is_escaped {
                            current.push(chars.next().unwrap());
                        } else {
                            current.push(ch);
                        }
                    } else {
                        current.push(ch);
                    }
                } else {
                    current.push(ch);
                }
            }
            None => match ch {
                '\'' | '"' => {
                    quote = Some(ch);
                    in_token = true;
                }
                #[cfg(not(windows))]
                '\\' => {
                    in_token = true;
                    if let Some(next) = chars.next() {
                        current.push(next);
                    } else {
                        return Err("External editor command has a trailing backslash.".into());
                    }
                }
                c if c.is_whitespace() => {
                    if in_token {
                        tokens.push(std::mem::take(&mut current));
                        in_token = false;
                    }
                }
                _ => {
                    current.push(ch);
                    in_token = true;
                }
            },
            Some(_) => unreachable!(),
        }
    }
    if quote.is_some() {
        return Err("External editor command has an unclosed quote.".into());
    }
    if in_token {
        tokens.push(current);
    }
    Ok(tokens)
}

#[cfg(test)]
mod test_hook {
    use std::cell::RefCell;
    use std::path::Path;

    type HookFn = Box<dyn FnMut(&Path) -> Result<(), String>>;

    thread_local! {
        static HOOK: RefCell<Option<HookFn>> = const { RefCell::new(None) };
    }

    pub(super) fn try_intercept(path: &Path) -> Option<Result<(), String>> {
        HOOK.with(|cell| cell.borrow_mut().as_mut().map(|f| f(path)))
    }

    /// Thread-local guard that intercepts `open_with_system_default` calls during
    /// tests and restores any previous hook on drop.
    pub struct SystemDefaultHookGuard {
        prev: Option<HookFn>,
    }

    impl Drop for SystemDefaultHookGuard {
        fn drop(&mut self) {
            HOOK.with(|cell| {
                *cell.borrow_mut() = self.prev.take();
            });
        }
    }

    pub fn install<F>(hook: F) -> SystemDefaultHookGuard
    where
        F: FnMut(&Path) -> Result<(), String> + 'static,
    {
        let prev = HOOK.with(|cell| cell.borrow_mut().replace(Box::new(hook)));
        SystemDefaultHookGuard { prev }
    }
}

#[cfg(test)]
pub fn install_system_default_test_hook<F>(hook: F) -> test_hook::SystemDefaultHookGuard
where
    F: FnMut(&Path) -> Result<(), String> + 'static,
{
    test_hook::install(hook)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custom_command_appends_file_when_no_placeholder() {
        let (prog, args) = build_custom_command("gvim -f", Path::new("/tmp/a b.rs"), 12).unwrap();
        assert_eq!(prog, OsString::from("gvim"));
        assert_eq!(
            args,
            vec![OsString::from("-f"), OsString::from("/tmp/a b.rs")]
        );
    }

    #[test]
    fn custom_command_substitutes_file_and_line_placeholders_and_quotes() {
        let (prog, args) = build_custom_command(
            r#""my editor" --goto {file}:{line}"#,
            Path::new("/tmp/main.rs"),
            42,
        )
        .unwrap();
        assert_eq!(prog, OsString::from("my editor"));
        assert_eq!(
            args,
            vec![OsString::from("--goto"), OsString::from("/tmp/main.rs:42")]
        );

        let (prog2, args2) =
            build_custom_command("nvim +{line} {file}", Path::new("/tmp/x.rs"), 7).unwrap();
        assert_eq!(prog2, OsString::from("nvim"));
        assert_eq!(
            args2,
            vec![OsString::from("+7"), OsString::from("/tmp/x.rs")]
        );
    }

    #[test]
    fn rejects_unclosed_quotes_and_empty_program() {
        assert!(build_custom_command("code \"unclosed", Path::new("a.rs"), 1).is_err());
        assert!(build_custom_command(r#""""#, Path::new("a.rs"), 1).is_err());
        assert!(build_custom_command("   ", Path::new("a.rs"), 1).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn system_default_prefixes_leading_dash_relative_paths() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let (_, args) = system_default_command(Path::new("-notes.txt"));
        assert_eq!(args, vec![OsString::from("./-notes.txt")]);
        let (_, abs_args) = system_default_command(Path::new("/tmp/-notes.txt"));
        assert_eq!(abs_args, vec![OsString::from("/tmp/-notes.txt")]);

        // Relative paths with ':' in the first segment receive "./" so xdg-open
        // does not treat them as a URI scheme.
        let (_, colon_args) = system_default_command(Path::new("foo:bar.txt"));
        assert_eq!(colon_args, vec![OsString::from("./foo:bar.txt")]);

        // Single-pass placeholder substitution preserves `{line}` in filenames
        // and prefixes leading-dash relative paths with "./".
        let (_, custom_args) = build_custom_command(
            "code -g {file}:{line}",
            Path::new("-src/{line}_fmt.rs"),
            17,
        )
        .unwrap();
        assert_eq!(
            custom_args,
            vec![
                OsString::from("-g"),
                OsString::from("./-src/{line}_fmt.rs:17"),
            ]
        );

        // Non-UTF-8 relative paths starting with '-' or '+' also receive the "./" prefix.
        let non_utf8 = Path::new(OsStr::from_bytes(b"-dir-\xff"));
        let (_, non_utf8_args) = system_default_command(non_utf8);
        assert_eq!(
            non_utf8_args,
            vec![OsStr::from_bytes(b"./-dir-\xff").to_os_string()]
        );

        let (_, plus_args) = system_default_command(Path::new("+q!notes.txt"));
        assert_eq!(plus_args, vec![OsString::from("./+q!notes.txt")]);
        let (_, abs_plus_args) = system_default_command(Path::new("/tmp/+q!notes.txt"));
        assert_eq!(abs_plus_args, vec![OsString::from("/tmp/+q!notes.txt")]);
        let (_, dot_plus_args) = system_default_command(Path::new("./+q!notes.txt"));
        assert_eq!(dot_plus_args, vec![OsString::from("./+q!notes.txt")]);
        let (_, vim_args) = build_custom_command("gvim -f", Path::new("+!id"), 1).unwrap();
        assert_eq!(
            vim_args,
            vec![OsString::from("-f"), OsString::from("./+!id")]
        );
        let non_utf8_plus = Path::new(OsStr::from_bytes(b"+cmd-\xff"));
        assert_eq!(
            safe_unix_path_arg(non_utf8_plus),
            OsStr::from_bytes(b"./+cmd-\xff").to_os_string()
        );
    }

    #[test]
    fn non_unix_path_arg_prefixes_leading_dash_and_plus_relative_paths() {
        assert_eq!(
            safe_non_unix_path_arg(Path::new("-flag.txt")),
            Path::new(".").join("-flag.txt").into_os_string()
        );
        assert_eq!(
            safe_non_unix_path_arg(Path::new("+cmd.txt")),
            Path::new(".").join("+cmd.txt").into_os_string()
        );
        assert_eq!(
            safe_non_unix_path_arg(Path::new("normal.txt")),
            OsString::from("normal.txt")
        );
        let abs = env::current_dir().unwrap().join("+cmd.txt");
        assert_eq!(safe_non_unix_path_arg(&abs), abs.as_os_str().to_os_string());
    }

    #[test]
    fn windows_system_default_file_guard_rejects_executables_and_absolutizes_relatives() {
        for ext in WINDOWS_EXECUTABLE_EXTENSIONS {
            let lower = format!("payload.{ext}");
            let upper = format!("PAYLOAD.{}", ext.to_ascii_uppercase());
            let trailing = format!("payload.{ext}.");
            assert!(is_windows_executable_extension(Path::new(&lower)), "{lower}");
            assert!(is_windows_executable_extension(Path::new(&upper)), "{upper}");
            assert!(
                is_windows_executable_extension(Path::new(&trailing)),
                "{trailing}"
            );
            let err = prepare_windows_system_default_file(Path::new(&lower)).unwrap_err();
            assert!(
                err.contains("explicit editor"),
                "error should direct user to configure an explicit editor: {err}"
            );
        }

        for ads in ["payload.exe::$DATA", "payload.exe. ::$DATA", "notes.txt:evil.exe"] {
            let err = prepare_windows_system_default_file(Path::new(ads)).unwrap_err();
            assert!(
                err.contains("alternate data stream"),
                "expected ADS rejection for {ads}: {err}"
            );
        }

        for dotfile in [".exe", ".bat", ".CMD", ".vbs."] {
            assert!(is_windows_executable_extension(Path::new(dotfile)), "{dotfile}");
            assert!(prepare_windows_system_default_file(Path::new(dotfile)).is_err(), "{dotfile}");
        }

        let cwd = env::current_dir().unwrap();
        for traversal in [
            PathBuf::from("payload.exe/x/.."),
            PathBuf::from("payload.exe::$DATA/x/.."),
            cwd.join("payload.bat/x/.."),
            cwd.join(".exe/x/.."),
            PathBuf::from(r"payload.exe\x\.."),
            cwd.join("payload.exe").join("   "),
            cwd.join("payload.exe").join("..."),
            cwd.join("payload.exe").join(" ."),
        ] {
            assert!(
                prepare_windows_system_default_file(&traversal).is_err(),
                "expected traversal rejection for {}",
                traversal.display()
            );
        }

        for safe in ["notes.txt", "main.rs", "setup.exe.txt", ".gitignore", "Makefile"] {
            assert!(!is_windows_executable_extension(Path::new(safe)), "{safe}");
        }
        assert_eq!(
            prepare_windows_system_default_file(Path::new("notepad")).unwrap(),
            cwd.join("notepad")
        );
        let abs = cwd.join("main.rs");
        assert_eq!(prepare_windows_system_default_file(&abs).unwrap(), abs);

        // Directory opening goes directly through `open_with_system_default` and must
        // not be blocked by executable-extension checks even if named like `dir.exe`.
        let dir_like = cwd.join("dir.exe");
        let _guard = install_system_default_test_hook(|_| Ok(()));
        open_with_system_default(&dir_like).unwrap();
    }

    #[test]
    fn system_default_test_hook_restores_outer_hook_and_fails_closed_when_uninstalled() {
        use std::cell::RefCell;
        use std::rc::Rc;

        let unhooked = std::panic::catch_unwind(|| open_with_system_default(Path::new("/tmp")));
        assert!(
            unhooked.is_err(),
            "unhooked open_with_system_default must panic in test builds rather than spawning an OS app"
        );

        let log: Rc<RefCell<Vec<&'static str>>> = Rc::new(RefCell::new(Vec::new()));
        let outer_log = Rc::clone(&log);
        let _outer = install_system_default_test_hook(move |_| {
            outer_log.borrow_mut().push("outer");
            Ok(())
        });
        open_with_system_default(Path::new("/tmp/a")).unwrap();
        {
            let inner_log = Rc::clone(&log);
            let _inner = install_system_default_test_hook(move |_| {
                inner_log.borrow_mut().push("inner");
                Ok(())
            });
            open_with_system_default(Path::new("/tmp/b")).unwrap();
        }
        open_with_system_default(Path::new("/tmp/c")).unwrap();
        assert_eq!(*log.borrow(), vec!["outer", "inner", "outer"]);
    }

    #[test]
    fn resolve_plan_handles_visual_editor_fallback_and_terminal_commands() {
        let file = Path::new("/tmp/sample.rs");
        let auto_cfg = ExternalEditorConfig {
            use_default_system_editor: false,
            command: String::new(),
        };

        assert_eq!(
            auto_cfg
                .resolve_plan_with_env(file, 42, Some("code -g {file}:{line}"), Some("vim"))
                .unwrap(),
            LaunchPlan::Command(
                OsString::from("code"),
                vec![OsString::from("-g"), OsString::from("/tmp/sample.rs:42")],
            )
        );

        for term_editor in ["vim", "nvim", "nano", "/usr/bin/vim", "emacs -nw"] {
            assert_eq!(
                auto_cfg
                    .resolve_plan_with_env(file, 42, None, Some(term_editor))
                    .unwrap(),
                LaunchPlan::SystemDefault,
                "expected {term_editor} to fall back to SystemDefault"
            );
        }

        assert_eq!(
            auto_cfg
                .resolve_plan_with_env(file, 42, Some("vim"), Some("gvim -f"))
                .unwrap(),
            LaunchPlan::Command(
                OsString::from("gvim"),
                vec![OsString::from("-f"), OsString::from("/tmp/sample.rs")],
            )
        );

        assert!(auto_cfg
            .resolve_plan_with_env(file, 42, None, None)
            .is_err());

        let term_custom = ExternalEditorConfig {
            use_default_system_editor: false,
            command: "vim".into(),
        };
        assert!(term_custom
            .resolve_plan_with_env(file, 42, None, None)
            .is_err());

        let gui_emacs = ExternalEditorConfig {
            use_default_system_editor: false,
            command: "emacs".into(),
        };
        assert_eq!(
            gui_emacs
                .resolve_plan_with_env(file, 42, None, None)
                .unwrap(),
            LaunchPlan::Command(
                OsString::from("emacs"),
                vec![OsString::from("/tmp/sample.rs")],
            )
        );
    }
}
