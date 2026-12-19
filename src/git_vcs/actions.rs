use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io;
use std::path::Path;

use super::{chunk_paths_for_argv, git_literal_command, GitEntry, GitSide, GitStatusKind};

/// Removes a single regular file or symlink from the working tree, refusing to
/// recursively delete directories (such as submodules or nested git repos).
fn remove_worktree_file_only(target: &Path) -> Result<bool, String> {
    let meta = match fs::symlink_metadata(target) {
        Ok(m) => m,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => {
            return Err(format!("Failed to inspect {}: {err}", target.display()));
        }
    };
    if meta.file_type().is_dir() {
        return Err(format!(
            "Refusing to recursively delete directory {}",
            target.display()
        ));
    }
    fs::remove_file(target)
        .map(|()| true)
        .map_err(|err| format!("Failed to delete {}: {err}", target.display()))
}

/// Reverts the specified entries back to `left`, restoring both index and working
/// tree when `left` is a Git tree/commit (and working tree when `left` is the index).
pub fn revert_entries(left: &GitSide, entries: &[&GitEntry]) -> Result<usize, String> {
    let mut by_repo: BTreeMap<&Path, Vec<&GitEntry>> = BTreeMap::new();
    for &entry in entries {
        if entry.can_revert(left) {
            by_repo.entry(&entry.repo_root).or_default().push(entry);
        }
    }
    if by_repo.is_empty() {
        return Ok(0);
    }

    let mut total = 0usize;
    for (repo_root, group) in by_repo {
        let mut restore_paths: Vec<&Path> = Vec::new();
        let mut restore_set: HashSet<&Path> = HashSet::new();
        let mut candidate_renamed_dests: Vec<&Path> = Vec::new();
        for entry in &group {
            let src = entry.left_path();
            if restore_set.insert(src) {
                restore_paths.push(src);
            }
            if matches!(entry.kind, GitStatusKind::Renamed) && entry.rel_path != src {
                candidate_renamed_dests.push(&entry.rel_path);
            }
        }
        // Never remove a rename destination that is also being restored in the same batch.
        let renamed_dests: Vec<&Path> = candidate_renamed_dests
            .into_iter()
            .filter(|dest| !restore_set.contains(dest))
            .collect();

        // Force literal pathspecs so filenames containing glob characters (`*`, `?`,
        // `[...]`) or leading `:` match only exact paths, and chunk to avoid argv limits.
        for chunk in chunk_paths_for_argv(&restore_paths) {
            let mut cmd = git_literal_command(repo_root);
            cmd.arg("restore");
            match left {
                GitSide::Tree { rev, .. } => {
                    cmd.args(["--staged", "--worktree"])
                        .arg(format!("--source={rev}"));
                }
                GitSide::Index => {
                    cmd.arg("--worktree");
                }
                GitSide::Worktree => {
                    return Err("Cannot revert when the left side is the working tree.".into());
                }
            }
            cmd.arg("--");
            for p in chunk {
                cmd.arg(p);
            }
            let output = cmd
                .output()
                .map_err(|err| format!("Failed to run git restore: {err}"))?;
            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                return Err(format!("git restore failed: {}", stderr.trim()));
            }
        }

        // Remove destination files created by renames from both index (when reverting
        // to a tree) and working tree.
        if !renamed_dests.is_empty() {
            if matches!(left, GitSide::Tree { .. }) {
                for chunk in chunk_paths_for_argv(&renamed_dests) {
                    let mut rm_cmd = git_literal_command(repo_root);
                    rm_cmd.args(["rm", "--cached", "--ignore-unmatch", "-q", "--"]);
                    for p in chunk {
                        rm_cmd.arg(p);
                    }
                    let rm_out = rm_cmd
                        .output()
                        .map_err(|err| format!("Failed to unstage renamed path: {err}"))?;
                    if !rm_out.status.success() {
                        let stderr = String::from_utf8_lossy(&rm_out.stderr);
                        return Err(format!("git rm --cached failed: {}", stderr.trim()));
                    }
                }
            }
            for dest in renamed_dests {
                let abs_dest = repo_root.join(dest);
                let _ = remove_worktree_file_only(&abs_dest)?;
            }
        }
        total += group.len();
    }
    Ok(total)
}

/// Deletes only regular files/symlinks corresponding to `entries` — never
/// recursively removing directories, submodules, or unmodified sibling files.
pub fn delete_worktree_entries(entries: &[&GitEntry]) -> Result<usize, String> {
    let mut deleted = 0usize;
    let mut errors = Vec::new();
    for entry in entries {
        if !entry.can_delete() {
            continue;
        }
        let target = entry.abs_worktree_path();
        match remove_worktree_file_only(&target) {
            Ok(true) => deleted += 1,
            Ok(false) => {}
            Err(err) => errors.push(err),
        }
    }
    if !errors.is_empty() {
        return Err(errors.join("; "));
    }
    Ok(deleted)
}

