use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::Instant;

use eframe::egui;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GitStatusKind {
    Modified,
    Added,
    Deleted,
    Renamed,
    Untracked,
    Conflicted,
    Other,
}

impl GitStatusKind {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Modified => "Modified",
            Self::Added => "Added",
            Self::Deleted => "Deleted",
            Self::Renamed => "Renamed",
            Self::Untracked => "Untracked",
            Self::Conflicted => "Conflicted",
            Self::Other => "Changed",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitEntry {
    pub rel_path: PathBuf,
    pub orig_path: Option<PathBuf>,
    pub index_code: char,
    pub worktree_code: char,
    pub kind: GitStatusKind,
}

impl GitEntry {
    pub fn display_path(&self) -> String {
        match &self.orig_path {
            Some(orig) => format!("{} -> {}", orig.display(), self.rel_path.display()),
            None => self.rel_path.display().to_string(),
        }
    }

    pub fn head_path(&self) -> &Path {
        self.orig_path.as_deref().unwrap_or(&self.rel_path)
    }
}

/// Builds a Git blob specification such as `HEAD:<path>` or `:2:<path>` while
/// preserving arbitrary non-UTF-8 path bytes on Unix.
pub fn git_blob_spec(prefix: &str, rel_path: &Path) -> OsString {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};
        let path_bytes = rel_path.as_os_str().as_bytes();
        let mut raw = Vec::with_capacity(prefix.len() + path_bytes.len());
        raw.extend_from_slice(prefix.as_bytes());
        raw.extend_from_slice(path_bytes);
        OsString::from_vec(raw)
    }
    #[cfg(not(unix))]
    {
        let mut spec = OsString::from(prefix);
        spec.push(rel_path.to_string_lossy().replace('\\', "/"));
        spec
    }
}

fn bytes_to_path_buf(bytes: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        PathBuf::from(OsStr::from_bytes(bytes))
    }
    #[cfg(not(unix))]
    {
        PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
    }
}

/// Creates a `git` command pinned to the C locale so status and error messages
/// are never localized.
fn git_command(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.env("LC_ALL", "C")
        .env_remove("LANGUAGE")
        .arg("-C")
        .arg(dir);
    cmd
}

pub struct GitScanResult {
    pub entries: Result<Vec<GitEntry>, String>,
    pub elapsed_ms: f32,
}

pub fn find_repo_root(path: &Path) -> Result<PathBuf, String> {
    let dir = if path.is_dir() {
        path
    } else {
        path.parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
    };
    let output = git_command(dir)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .map_err(|err| format!("Failed to run git: {err}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("Not a Git repository ({}): {}", path.display(), stderr.trim()));
    }
    let mut raw = output.stdout.as_slice();
    while let Some(&last) = raw.last() {
        if last == b'\n' || last == b'\r' {
            raw = &raw[..raw.len() - 1];
        } else {
            break;
        }
    }
    Ok(bytes_to_path_buf(raw))
}

pub fn repo_relative_path(repo_root: &Path, file_path: &Path) -> Result<PathBuf, String> {
    let abs_root = repo_root.canonicalize().unwrap_or_else(|_| repo_root.to_path_buf());
    // Canonicalize only the parent directory so tracked symlinks retain their repository path.
    let abs_file = match (file_path.parent(), file_path.file_name()) {
        (Some(parent), Some(name)) => {
            let dir = if parent.as_os_str().is_empty() {
                Path::new(".")
            } else {
                parent
            };
            dir.canonicalize()
                .map(|p| p.join(name))
                .unwrap_or_else(|_| file_path.to_path_buf())
        }
        _ => file_path.to_path_buf(),
    };
    let rel = abs_file.strip_prefix(&abs_root).map_err(|_| {
        format!(
            "{} is outside repository root {}",
            file_path.display(),
            repo_root.display()
        )
    })?;
    #[cfg(unix)]
    {
        Ok(rel.to_path_buf())
    }
    #[cfg(not(unix))]
    {
        Ok(PathBuf::from(rel.to_string_lossy().replace('\\', "/")))
    }
}

pub fn spawn_status_scan(ctx: egui::Context, repo_root: PathBuf) -> Receiver<GitScanResult> {
    let (tx, rx) = mpsc::channel();
    thread::Builder::new()
        .name("meldrs-git-status".into())
        .spawn(move || {
            let started = Instant::now();
            let entries = run_git_status(&repo_root);
            let _ = tx.send(GitScanResult {
                entries,
                elapsed_ms: started.elapsed().as_secs_f32() * 1000.0,
            });
            ctx.request_repaint();
        })
        .expect("failed to spawn git status thread");
    rx
}

fn run_git_status(repo_root: &Path) -> Result<Vec<GitEntry>, String> {
    let output = git_command(repo_root)
        .args(["status", "--porcelain=v1", "-z", "-uall"])
        .output()
        .map_err(|err| format!("Failed to invoke git status: {err}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("git status failed: {}", stderr.trim()));
    }
    Ok(parse_porcelain_z(&output.stdout))
}

/// Reads the raw bytes of a Git blob specification (e.g. `HEAD:src/main.rs` or
/// `:2:src/main.rs`), returning `Ok(None)` when Git reports the path or index
/// stage is absent and `Err` for other failures.
pub fn read_git_blob(repo_root: &Path, spec: &OsStr) -> Result<Option<Vec<u8>>, String> {
    let output = git_command(repo_root)
        .arg("cat-file")
        .arg("blob")
        .arg(spec)
        .output()
        .map_err(|err| format!("Failed to invoke git cat-file: {err}"))?;
    if output.status.success() {
        return Ok(Some(output.stdout));
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let trimmed = stderr.trim();
    if is_missing_git_object(trimmed) {
        return Ok(None);
    }
    Err(format!(
        "git cat-file blob {} failed: {trimmed}",
        spec.to_string_lossy()
    ))
}

fn is_missing_git_object(stderr: &str) -> bool {
    stderr.contains("does not exist in")
        || stderr.contains("exists on disk, but not in")
        || stderr.contains("is in the index, but not at stage")
        || stderr.contains("Not a valid object name")
}

pub fn parse_porcelain_z(raw: &[u8]) -> Vec<GitEntry> {
    let mut entries = Vec::new();
    let mut parts = raw.split(|&b| b == 0);
    while let Some(record) = parts.next() {
        if record.len() < 4 || record[2] != b' ' {
            continue;
        }
        let x = record[0] as char;
        let y = record[1] as char;
        let rel_path = bytes_to_path_buf(&record[3..]);
        let orig_path = if matches!(x, 'R' | 'C') || matches!(y, 'R' | 'C') {
            parts.next().map(bytes_to_path_buf)
        } else {
            None
        };
        let kind = classify_codes(x, y);
        entries.push(GitEntry {
            rel_path,
            orig_path,
            index_code: x,
            worktree_code: y,
            kind,
        });
    }
    entries
}

fn classify_codes(x: char, y: char) -> GitStatusKind {
    match (x, y) {
        ('?', '?') => GitStatusKind::Untracked,
        ('U', _) | (_, 'U') | ('A', 'A') | ('D', 'D') => GitStatusKind::Conflicted,
        ('R', _) | (_, 'R') => GitStatusKind::Renamed,
        ('A', _) | (_, 'A') => GitStatusKind::Added,
        ('D', _) | (_, 'D') => GitStatusKind::Deleted,
        ('M', _) | (_, 'M') | ('T', _) | (_, 'T') => GitStatusKind::Modified,
        _ => GitStatusKind::Other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_porcelain_v1_nul_records() {
        let raw = b" M src/lib.rs\0R  new name.rs\0old name.rs\0?? untracked.txt\0UU conflict.rs\0 D gone.rs\0";
        let entries = parse_porcelain_z(raw);
        assert_eq!(entries.len(), 5);
        assert_eq!(entries[0].kind, GitStatusKind::Modified);
        assert_eq!(entries[0].rel_path, PathBuf::from("src/lib.rs"));
        assert_eq!(entries[1].kind, GitStatusKind::Renamed);
        assert_eq!(entries[1].rel_path, PathBuf::from("new name.rs"));
        assert_eq!(entries[1].orig_path.as_deref(), Some(Path::new("old name.rs")));
        assert_eq!(entries[2].kind, GitStatusKind::Untracked);
        assert_eq!(entries[3].kind, GitStatusKind::Conflicted);
        assert_eq!(entries[4].kind, GitStatusKind::Deleted);
    }

    #[cfg(unix)]
    #[test]
    fn preserves_non_utf8_git_paths_and_reads_blobs_with_c_locale() {
        use std::os::unix::ffi::OsStrExt;

        let raw = b" M dir/bad\xffname.txt\0R  new\xfe.txt\0old\xfd.txt\0";
        let entries = parse_porcelain_z(raw);
        assert_eq!(entries.len(), 2);
        assert_eq!(
            entries[0].rel_path.as_os_str().as_bytes(),
            b"dir/bad\xffname.txt"
        );
        assert_eq!(entries[1].rel_path.as_os_str().as_bytes(), b"new\xfe.txt");
        assert_eq!(
            entries[1].orig_path.as_ref().unwrap().as_os_str().as_bytes(),
            b"old\xfd.txt"
        );

        // End-to-end test in a temporary Git repository with a non-UTF-8 filename.
        let dir = tempfile::tempdir().unwrap();
        let run_git = |args: &[&str]| {
            let st = Command::new("git")
                .env("LC_ALL", "C")
                .arg("-C")
                .arg(dir.path())
                .args(args)
                .status()
                .expect("git must be installed");
            assert!(st.success(), "git {args:?} failed");
        };
        run_git(&["init", "-q"]);
        run_git(&["config", "user.email", "test@example.com"]);
        run_git(&["config", "user.name", "Test"]);

        let non_utf8_rel = Path::new(OsStr::from_bytes(b"file_\xff.txt"));
        let full = dir.path().join(non_utf8_rel);
        std::fs::write(&full, b"v1\n").unwrap();
        let add_st = Command::new("git")
            .env("LC_ALL", "C")
            .arg("-C")
            .arg(dir.path())
            .arg("add")
            .arg(non_utf8_rel)
            .status()
            .unwrap();
        assert!(add_st.success());
        run_git(&["commit", "-q", "-m", "init"]);

        // Modify working tree file and add a brand-new untracked file to test missing HEAD blob.
        std::fs::write(&full, b"v2\n").unwrap();
        let status_entries = run_git_status(dir.path()).unwrap();
        assert_eq!(status_entries.len(), 1);
        assert_eq!(status_entries[0].rel_path, non_utf8_rel);

        let head_spec = git_blob_spec("HEAD:", &status_entries[0].rel_path);
        assert_eq!(
            read_git_blob(dir.path(), &head_spec).unwrap(),
            Some(b"v1\n".to_vec())
        );

        let missing_spec = git_blob_spec("HEAD:", Path::new("never_existed.txt"));
        assert_eq!(read_git_blob(dir.path(), &missing_spec).unwrap(), None);
    }
}
