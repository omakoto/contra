use std::env;
use std::ffi::OsString;
use std::path::Path;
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

impl ExternalEditorConfig {
    pub fn open_file(&self, path: &Path, line_one_based: usize) -> Result<(), String> {
        let (program, args) = match self.resolve_plan(path, line_one_based)? {
            LaunchPlan::SystemDefault => {
                #[cfg(target_os = "windows")]
                {
                    return open_with_shell_execute(path);
                }
                #[cfg(not(target_os = "windows"))]
                {
                    system_default_command(path)
                }
            }
            LaunchPlan::Command(program, args) => (program, args),
        };
        let mut cmd = Command::new(&program);
        crate::clear_inherited_gl_fallback(&mut cmd);
        let mut child = cmd
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|err| format!("Failed to launch '{}': {err}", program.to_string_lossy()))?;
        // Reap the spawned process in a background thread so short-lived launchers
        // (such as xdg-open or code) do not remain as defunct zombie processes.
        let _ = std::thread::Builder::new()
            .name("external-editor-reaper".into())
            .spawn(move || {
                let _ = child.wait();
            });
        Ok(())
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
    // Prefix relative paths starting with '-' with "./" so launchers like
    // `xdg-open` or `open` cannot interpret the filename as a CLI flag.
    if path.is_relative()
        && path
            .as_os_str()
            .to_str()
            .is_some_and(|s| s.starts_with('-'))
    {
        return Path::new(".").join(path).into_os_string();
    }
    path.as_os_str().to_os_string()
}

#[cfg(target_os = "windows")]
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
            "Failed to open '{}' with system default editor (ShellExecuteW error {rc})",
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
    let line_str = line_one_based.max(1).to_string();
    let mut saw_file_placeholder = false;
    let mut args = Vec::with_capacity(arg_tokens.len() + 1);
    for tok in arg_tokens {
        if tok == "{file}" {
            saw_file_placeholder = true;
            args.push(path.as_os_str().to_os_string());
        } else if tok.contains("{file}") || tok.contains("{line}") {
            if tok.contains("{file}") {
                saw_file_placeholder = true;
            }
            let replaced = tok
                .replace("{file}", &path.to_string_lossy())
                .replace("{line}", &line_str);
            args.push(OsString::from(replaced));
        } else {
            args.push(OsString::from(tok));
        }
    }
    if !saw_file_placeholder {
        args.push(path.as_os_str().to_os_string());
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
                        if matches!(next, '"' | '\\' | '$' | '`') {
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
        let (_, args) = system_default_command(Path::new("-notes.txt"));
        assert_eq!(args, vec![OsString::from("./-notes.txt")]);
        let (_, abs_args) = system_default_command(Path::new("/tmp/-notes.txt"));
        assert_eq!(abs_args, vec![OsString::from("/tmp/-notes.txt")]);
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
