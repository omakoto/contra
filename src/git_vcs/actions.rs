use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io;
use std::path::Path;
#[cfg(windows)]
use std::path::PathBuf;

use super::{chunk_paths_for_argv, git_literal_command, GitEntry, GitSide, GitStatusKind};

#[cfg(unix)]
type FileId = (u64, u64);
#[cfg(windows)]
type FileId = PathBuf;
#[cfg(not(any(unix, windows)))]
#[derive(PartialEq, Eq, Hash)]
enum FileId {}

/// Returns a platform-specific on-disk identity without following Unix leaf symlinks,
/// or `None` when the path cannot be inspected.
fn file_identity(path: &Path) -> Option<FileId> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        fs::symlink_metadata(path).ok().map(|m| (m.dev(), m.ino()))
    }
    #[cfg(windows)]
    {
        fs::canonicalize(path).ok()
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        None
    }
}

#[cfg(test)]
pub(super) fn same_file_on_disk(a: &Path, b: &Path) -> bool {
    file_identity(a).is_some_and(|id| file_identity(b).as_ref() == Some(&id))
}

fn collect_restored_file_ids(repo_root: &Path, restore_paths: &[&Path]) -> HashSet<FileId> {
    restore_paths
        .iter()
        .filter_map(|src| file_identity(&repo_root.join(src)))
        .collect()
}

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
    let mut errors = Vec::new();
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
        // Never remove a rename destination that is also being restored in the same batch,
        // and deduplicate repeated destinations so each path is processed once.
        let mut seen_dests: HashSet<&Path> = HashSet::new();
        let renamed_dests: Vec<&Path> = candidate_renamed_dests
            .into_iter()
            .filter(|dest| !restore_set.contains(dest) && seen_dests.insert(dest))
            .collect();

        // Force literal pathspecs so filenames containing glob characters (`*`, `?`,
        // `[...]`) or leading `:` match only exact paths, and chunk to avoid argv limits.
        let mut group_failed = false;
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
            match cmd.output() {
                Ok(output) if output.status.success() => {}
                Ok(output) => {
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    errors.push(format!("git restore failed: {}", stderr.trim()));
                    group_failed = true;
                    break;
                }
                Err(err) => {
                    errors.push(format!("Failed to run git restore: {err}"));
                    group_failed = true;
                    break;
                }
            }
        }
        if group_failed {
            continue;
        }

        // Remove destination files created by renames from both index (when reverting
        // to a tree) and working tree. Only unlink destinations whose index removal
        // succeeded, and skip paths that refer to the same on-disk file as a restored
        // source (such as case-only renames on case-insensitive filesystems).
        let mut failed_dests: HashSet<&Path> = HashSet::new();
        if !renamed_dests.is_empty() {
            let dests_to_unlink = if matches!(left, GitSide::Tree { .. }) {
                let mut unstaged = Vec::with_capacity(renamed_dests.len());
                for chunk in chunk_paths_for_argv(&renamed_dests) {
                    let mut rm_cmd = git_literal_command(repo_root);
                    rm_cmd.args(["rm", "--cached", "--ignore-unmatch", "-q", "--"]);
                    for p in chunk {
                        rm_cmd.arg(p);
                    }
                    match rm_cmd.output() {
                        Ok(rm_out) if rm_out.status.success() => {
                            unstaged.extend_from_slice(chunk);
                        }
                        Ok(rm_out) => {
                            let stderr = String::from_utf8_lossy(&rm_out.stderr);
                            errors.push(format!("git rm --cached failed: {}", stderr.trim()));
                            failed_dests.extend(chunk.iter().copied());
                        }
                        Err(err) => {
                            errors.push(format!("Failed to unstage renamed path: {err}"));
                            failed_dests.extend(chunk.iter().copied());
                        }
                    }
                }
                unstaged
            } else {
                renamed_dests
            };
            if !dests_to_unlink.is_empty() {
                let restored_ids = collect_restored_file_ids(repo_root, &restore_paths);
                for dest in dests_to_unlink {
                    let abs_dest = repo_root.join(dest);
                    if file_identity(&abs_dest).is_some_and(|id| restored_ids.contains(&id)) {
                        continue;
                    }
                    if let Err(err) = remove_worktree_file_only(&abs_dest) {
                        errors.push(err);
                        failed_dests.insert(dest);
                    }
                }
            }
        }
        for entry in &group {
            let dest_failed = matches!(entry.kind, GitStatusKind::Renamed)
                && entry.rel_path != entry.left_path()
                && failed_dests.contains(entry.rel_path.as_path());
            if !dest_failed {
                total += 1;
            }
        }
    }
    if !errors.is_empty() {
        return Err(if total > 0 {
            format!("Reverted {total} file(s); errors: {}", errors.join("; "))
        } else {
            errors.join("; ")
        });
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

