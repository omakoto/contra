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
    pub rel_path: String,
    pub orig_path: Option<String>,
    pub index_code: char,
    pub worktree_code: char,
    pub kind: GitStatusKind,
}

impl GitEntry {
    pub fn display_path(&self) -> String {
        match &self.orig_path {
            Some(orig) => format!("{orig} -> {}", self.rel_path),
            None => self.rel_path.clone(),
        }
    }

    pub fn head_path(&self) -> &str {
        self.orig_path.as_deref().unwrap_or(&self.rel_path)
    }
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
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .map_err(|err| format!("Failed to run git: {err}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("Not a Git repository ({}): {}", path.display(), stderr.trim()));
    }
    let root = String::from_utf8_lossy(&output.stdout)
        .trim_end_matches(['\r', '\n'])
        .to_owned();
    Ok(PathBuf::from(root))
}

pub fn repo_relative_path(repo_root: &Path, file_path: &Path) -> Result<String, String> {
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
    Ok(rel.to_string_lossy().replace('\\', "/"))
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
    let output = Command::new("git")
        .arg("-C")
        .arg(repo_root)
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
pub fn read_git_blob(repo_root: &Path, spec: &str) -> Result<Option<Vec<u8>>, String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["cat-file", "blob", spec])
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
    Err(format!("git cat-file blob {spec} failed: {trimmed}"))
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
        let rel_path = String::from_utf8_lossy(&record[3..]).into_owned();
        let orig_path = if matches!(x, 'R' | 'C') || matches!(y, 'R' | 'C') {
            parts.next().map(|p| String::from_utf8_lossy(p).into_owned())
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
        assert_eq!(entries[0].rel_path, "src/lib.rs");
        assert_eq!(entries[1].kind, GitStatusKind::Renamed);
        assert_eq!(entries[1].rel_path, "new name.rs");
        assert_eq!(entries[1].orig_path.as_deref(), Some("old name.rs"));
        assert_eq!(entries[2].kind, GitStatusKind::Untracked);
        assert_eq!(entries[3].kind, GitStatusKind::Conflicted);
        assert_eq!(entries[4].kind, GitStatusKind::Deleted);
    }
}
