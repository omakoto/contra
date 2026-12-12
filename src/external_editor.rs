use std::env;
use std::ffi::OsString;
use std::path::Path;
use std::process::{Command, Stdio};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExternalEditorConfig {
    pub use_default_system_editor: bool,
    pub command: String,
}

impl ExternalEditorConfig {
    pub fn open_file(&self, path: &Path, line_one_based: usize) -> Result<(), String> {
        let (program, args) = self.build_command(path, line_one_based)?;
        let mut child = Command::new(&program)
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

    fn build_command(
        &self,
        path: &Path,
        line_one_based: usize,
    ) -> Result<(OsString, Vec<OsString>), String> {
        if self.use_default_system_editor {
            return Ok(system_default_command(path));
        }
        let configured = self.command.trim();
        let fallback_env;
        let cmd_line = if !configured.is_empty() {
            configured
        } else {
            fallback_env = env::var("EDITOR")
                .ok()
                .filter(|v| !v.trim().is_empty())
                .or_else(|| env::var("VISUAL").ok().filter(|v| !v.trim().is_empty()))
                .unwrap_or_default();
            fallback_env.trim()
        };
        if cmd_line.is_empty() {
            return Err(
                "No external editor command configured (set one in Settings -> Editor or $EDITOR)."
                    .into(),
            );
        }
        build_custom_command(cmd_line, path, line_one_based)
    }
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

fn system_default_command(path: &Path) -> (OsString, Vec<OsString>) {
    #[cfg(target_os = "macos")]
    {
        (OsString::from("open"), vec![safe_unix_path_arg(path)])
    }
    #[cfg(target_os = "windows")]
    {
        (
            OsString::from("cmd"),
            vec![
                OsString::from("/C"),
                OsString::from("start"),
                OsString::from(""),
                path.as_os_str().to_os_string(),
            ],
        )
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
}
