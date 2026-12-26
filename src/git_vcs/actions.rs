use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use super::{chunk_paths_for_argv, git_literal_command, GitEntry, GitSide, GitStatusKind};

#[cfg(unix)]
type FileId = (u64, u64);
#[cfg(windows)]
type FileId = (u32, u32, u32);
#[cfg(not(any(unix, windows)))]
#[derive(PartialEq, Eq, Hash)]
enum FileId {}

/// Captures raw `git ls-files --stage -z` records (`<mode> <oid> <stage>\t<path>`)
/// so unstaged rename destinations can be put back into the index on rollback
/// without modifying the working tree.
fn snapshot_staged_entries(
    repo_root: &Path,
    paths: &[&Path],
) -> Result<HashMap<PathBuf, Vec<Vec<u8>>>, String> {
    let mut cmd = git_literal_command(repo_root);
    cmd.args(["ls-files", "--stage", "-z", "--"]);
    for p in paths {
        cmd.arg(p);
    }
    let output = cmd
        .output()
        .map_err(|err| format!("Failed to snapshot staged index entries: {err}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("git ls-files --stage failed: {}", stderr.trim()));
    }
    let mut map: HashMap<PathBuf, Vec<Vec<u8>>> = HashMap::new();
    for rec in output.stdout.split(|&b| b == 0) {
        let Some(tab) = rec.iter().position(|&b| b == b'\t') else {
            continue;
        };
        let path_bytes = &rec[tab + 1..];
        #[cfg(unix)]
        let path = {
            use std::ffi::OsStr;
            use std::os::unix::ffi::OsStrExt;
            PathBuf::from(OsStr::from_bytes(path_bytes))
        };
        #[cfg(not(unix))]
        let path = PathBuf::from(String::from_utf8_lossy(path_bytes).into_owned());
        map.entry(path).or_default().push(rec.to_vec());
    }
    Ok(map)
}

fn restore_staged_entries(repo_root: &Path, records: &[&[u8]]) -> Result<(), String> {
    if records.is_empty() {
        return Ok(());
    }
    let mut cmd = git_literal_command(repo_root);
    cmd.args(["update-index", "-z", "--index-info"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|err| format!("Failed to start git update-index for rollback: {err}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        let mut write_err = None;
        for rec in records {
            if let Err(err) = stdin.write_all(rec).and_then(|()| stdin.write_all(b"\0")) {
                write_err = Some(err);
                break;
            }
        }
        drop(stdin);
        let output = child
            .wait_with_output()
            .map_err(|err| format!("Failed waiting for git update-index rollback: {err}"))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let detail = stderr.trim();
            return Err(if !detail.is_empty() {
                format!("git update-index rollback failed: {detail}")
            } else if let Some(err) = write_err {
                format!("git update-index rollback failed ({}): {err}", output.status)
            } else {
                format!("git update-index rollback failed ({})", output.status)
            });
        }
        if let Some(err) = write_err {
            return Err(format!(
                "Failed writing rollback entries to git update-index: {err}"
            ));
        }
    }
    Ok(())
}

/// Returns a platform-specific on-disk identity without following leaf symlinks,
/// or `None` when the path cannot be inspected.
fn file_identity(path: &Path) -> Option<FileId> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        fs::symlink_metadata(path).ok().map(|m| (m.dev(), m.ino()))
    }
    #[cfg(windows)]
    {
        use std::ffi::c_void;
        use std::ptr::{null, null_mut};

        #[repr(C)]
        struct FileTime {
            low: u32,
            high: u32,
        }

        #[repr(C)]
        struct ByHandleFileInformation {
            file_attributes: u32,
            creation_time: FileTime,
            last_access_time: FileTime,
            last_write_time: FileTime,
            volume_serial_number: u32,
            file_size_high: u32,
            file_size_low: u32,
            number_of_links: u32,
            file_index_high: u32,
            file_index_low: u32,
        }

        #[link(name = "kernel32")]
        extern "system" {
            fn CreateFileW(
                lp_file_name: *const u16,
                dw_desired_access: u32,
                dw_share_mode: u32,
                lp_security_attributes: *const c_void,
                dw_creation_disposition: u32,
                dw_flags_and_attributes: u32,
                h_template_file: *mut c_void,
            ) -> *mut c_void;
            fn GetFileInformationByHandle(
                h_file: *mut c_void,
                lp_file_information: *mut ByHandleFileInformation,
            ) -> i32;
            fn CloseHandle(h_object: *mut c_void) -> i32;
        }

        const FILE_SHARE_ALL: u32 = 0x0000_0001 | 0x0000_0002 | 0x0000_0004;
        const OPEN_EXISTING: u32 = 3;
        // Open without dereferencing leaf symlinks/reparse points and allow
        // directory handles so dangling symlinks and reparse points yield their own ID.
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        const INVALID_HANDLE_VALUE: *mut c_void = (-1isize) as *mut c_void;

        let wide = crate::encode_win32_path(path).ok()?;
        // SAFETY: `wide` is NUL-terminated for the call; `dw_desired_access == 0`
        // queries metadata only without opening file contents.
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                0,
                FILE_SHARE_ALL,
                null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                null_mut(),
            )
        };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return None;
        }
        let mut info = std::mem::MaybeUninit::<ByHandleFileInformation>::zeroed();
        // SAFETY: `handle` is a valid open Win32 handle and `info` matches
        // `BY_HANDLE_FILE_INFORMATION`'s exact C layout.
        let ok = unsafe { GetFileInformationByHandle(handle, info.as_mut_ptr()) };
        // SAFETY: `handle` is owned here and closed exactly once.
        unsafe {
            CloseHandle(handle);
        }
        if ok == 0 {
            return None;
        }
        // SAFETY: `GetFileInformationByHandle` returned non-zero and initialized `info`.
        let info = unsafe { info.assume_init() };
        Some((
            info.volume_serial_number,
            info.file_index_high,
            info.file_index_low,
        ))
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

fn collect_restored_file_ids(
    repo_root: &Path,
    restore_paths: &HashSet<&Path>,
) -> HashSet<FileId> {
    restore_paths
        .iter()
        .filter_map(|src| file_identity(&crate::join_git_rel_path(repo_root, src)))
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

        if matches!(left, GitSide::Worktree) {
            return Err("Cannot revert when the left side is the working tree.".into());
        }

        // Unstage rename destinations before `git restore --worktree` so on
        // case-insensitive filesystems a staged case-only rename with staged edits
        // still matches the worktree during `git rm --cached` instead of being
        // overwritten first (and failed unstages leave aliased worktree edits intact).
        // Snapshot staged index entries before unstaging so a subsequent `git restore`
        // failure can put untouched rename destinations back into the index instead
        // of leaving them unstaged.
        let mut failed_dests: HashSet<&Path> = HashSet::new();
        let mut staged_snapshot: HashMap<PathBuf, Vec<Vec<u8>>> = HashMap::new();
        let dests_to_unlink = if !renamed_dests.is_empty() && matches!(left, GitSide::Tree { .. }) {
            let mut unstaged = Vec::with_capacity(renamed_dests.len());
            for chunk in chunk_paths_for_argv(&renamed_dests) {
                match snapshot_staged_entries(repo_root, chunk) {
                    Ok(entries) => staged_snapshot.extend(entries),
                    Err(err) => {
                        errors.push(err);
                        failed_dests.extend(chunk.iter().copied());
                        continue;
                    }
                }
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

        let active_restore_paths: Vec<&Path> = if failed_dests.is_empty() {
            restore_paths
        } else {
            let mut needed: HashSet<&Path> = HashSet::new();
            for entry in &group {
                let dest_failed = matches!(entry.kind, GitStatusKind::Renamed)
                    && entry.rel_path != entry.left_path()
                    && failed_dests.contains(entry.rel_path.as_path());
                if !dest_failed {
                    needed.insert(entry.left_path());
                }
            }
            restore_paths
                .into_iter()
                .filter(|p| needed.contains(p))
                .collect()
        };

        // Force literal pathspecs so filenames containing glob characters (`*`, `?`,
        // `[...]`) or leading `:` match only exact paths, and chunk to avoid argv limits.
        let mut group_failed = false;
        let mut restored_sources: HashSet<&Path> = HashSet::new();
        let mut index_restored_sources: HashSet<&Path> = HashSet::new();
        let mut failed_chunk_paths: Vec<&Path> = Vec::new();
        let is_tree_restore = matches!(left, GitSide::Tree { .. });
        let rename_source_set: HashSet<&Path> = group
            .iter()
            .filter(|e| matches!(e.kind, GitStatusKind::Renamed) && e.rel_path != e.left_path())
            .map(|e| e.left_path())
            .collect();
        for chunk in chunk_paths_for_argv(&active_restore_paths) {
            let chunk_rename_sources: Vec<&Path> = if is_tree_restore && !staged_snapshot.is_empty()
            {
                chunk
                    .iter()
                    .copied()
                    .filter(|p| rename_source_set.contains(p))
                    .collect()
            } else {
                Vec::new()
            };
            let pre_source_stage = if chunk_rename_sources.is_empty() {
                None
            } else {
                // Abort before invoking `git restore` if the pre-chunk index cannot be
                // snapshotted, so we never guess whether a partial chunk staged a source.
                match snapshot_staged_entries(repo_root, &chunk_rename_sources) {
                    Ok(snapshot) => Some(snapshot),
                    Err(err) => {
                        errors.push(err);
                        group_failed = true;
                        break;
                    }
                }
            };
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
                GitSide::Worktree => unreachable!("checked above"),
            }
            cmd.arg("--");
            for p in chunk {
                cmd.arg(p);
            }
            match cmd.output() {
                Ok(output) if output.status.success() => {
                    restored_sources.extend(chunk.iter().copied());
                }
                Ok(output) => {
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    errors.push(format!("git restore failed: {}", stderr.trim()));
                    // `git restore --staged --worktree` does not roll back earlier paths
                    // in a failed chunk; inspect which rename sources already entered or
                    // changed in the index so we do not re-stage both source and dest.
                    if let Some(pre) = pre_source_stage {
                        if let Ok(post) = snapshot_staged_entries(repo_root, &chunk_rename_sources)
                        {
                            for src in chunk_rename_sources {
                                if post.contains_key(src) && post.get(src) != pre.get(src) {
                                    index_restored_sources.insert(src);
                                }
                            }
                        } else {
                            // Fail safe against re-staging duplicate case-aliased entries
                            // if the post-failure index cannot be inspected.
                            index_restored_sources.extend(chunk_rename_sources);
                        }
                    }
                    failed_chunk_paths.extend(chunk.iter().copied());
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
        if group_failed && !staged_snapshot.is_empty() {
            let mut rollback_records: Vec<&[u8]> = Vec::new();
            for dest in &dests_to_unlink {
                let source_restored = group.iter().any(|entry| {
                    matches!(entry.kind, GitStatusKind::Renamed)
                        && entry.rel_path == *dest
                        && (restored_sources.contains(entry.left_path())
                            || index_restored_sources.contains(entry.left_path()))
                });
                if source_restored {
                    continue;
                }
                if let Some(records) = staged_snapshot.get(*dest) {
                    rollback_records.extend(records.iter().map(Vec::as_slice));
                }
            }
            if let Err(err) = restore_staged_entries(repo_root, &rollback_records) {
                errors.push(err);
            }
        }

        // Unlink worktree rename destinations whose paired source was restored in a
        // succeeded chunk (skipping paths aliasing a restored source on disk, such as
        // case-only renames on case-insensitive filesystems).
        if !dests_to_unlink.is_empty() && !restored_sources.is_empty() {
            // Also protect files from a partially failed chunk so an unlink for an
            // earlier chunk cannot delete a case-alias already restored in that chunk.
            let restored_ids = if failed_chunk_paths.is_empty() {
                collect_restored_file_ids(repo_root, &restored_sources)
            } else {
                let mut protected = restored_sources.clone();
                protected.extend(failed_chunk_paths.iter().copied());
                collect_restored_file_ids(repo_root, &protected)
            };
            for dest in dests_to_unlink {
                let all_sources_restored = group.iter().all(|entry| {
                    !(matches!(entry.kind, GitStatusKind::Renamed) && entry.rel_path == dest)
                        || restored_sources.contains(entry.left_path())
                });
                if !all_sources_restored {
                    continue;
                }
                let abs_dest = crate::join_git_rel_path(repo_root, dest);
                if file_identity(&abs_dest).is_some_and(|id| restored_ids.contains(&id)) {
                    continue;
                }
                if let Err(err) = remove_worktree_file_only(&abs_dest) {
                    errors.push(err);
                    failed_dests.insert(dest);
                }
            }
        }
        for entry in &group {
            let dest_failed = matches!(entry.kind, GitStatusKind::Renamed)
                && entry.rel_path != entry.left_path()
                && failed_dests.contains(entry.rel_path.as_path());
            if restored_sources.contains(entry.left_path()) && !dest_failed {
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

