use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::tree_list::FileLineDelta;

use super::{bytes_to_path_buf, GitEntry, GitStatusKind};

fn build_porcelain_entry(
    repo_root: &Path,
    x: char,
    y: char,
    raw_path: &[u8],
    orig_path: Option<PathBuf>,
) -> Option<GitEntry> {
    let is_dir_entry = raw_path.ends_with(b"/");
    let trimmed_path = raw_path.strip_suffix(b"/").unwrap_or(raw_path);
    let rel_path = bytes_to_path_buf(trimmed_path);
    let kind = classify_codes(x, y);
    // Untracked, newly added, `UA` (added by them), `DU` (deleted by us), and
    // `DD` (deleted by both) are absent from HEAD; `AU` and `AA` exist in HEAD (stage 2).
    let left_present = matches!((x, y), ('A', 'U') | ('A', 'A'))
        || !matches!((x, y), ('?', '?') | ('A', _) | (_, 'A') | ('D', 'U') | ('D', 'D'));
    // `UD` and `DU` keep a file in the working tree (ours for `UD`, stage 3 / theirs
    // for `DU`), whereas `DD`, `D `, and `*D` have no working-tree file.
    let missing_in_worktree = matches!(
        (x, y),
        ('D', ' ') | ('D', 'D') | (' ', 'D') | ('M', 'D') | ('A', 'D') | ('R', 'D') | ('C', 'D')
    );
    // Skip directory entries (such as submodules or untracked nested git repositories),
    // but preserve deleted tracked files even if an untracked directory now occupies that path.
    // `symlink_metadata` avoids following tracked symlinks that happen to target a directory.
    if is_dir_entry
        || (!missing_in_worktree
            && fs::symlink_metadata(repo_root.join(&rel_path))
                .is_ok_and(|m| m.file_type().is_dir()))
    {
        return None;
    }
    let right_present = !missing_in_worktree;
    Some(GitEntry {
        repo_root: repo_root.to_path_buf(),
        tree_path: rel_path.clone(),
        rel_path,
        orig_path,
        status_code: format!("{x}{y}"),
        similarity: None,
        kind,
        left_present,
        right_present,
        right_is_symlink: false,
    })
}

#[cfg(test)]
pub fn parse_porcelain_z(repo_root: &Path, raw: &[u8]) -> Vec<GitEntry> {
    let mut entries = Vec::new();
    let mut parts = raw.split(|&b| b == 0);
    while let Some(record) = parts.next() {
        if record.len() < 4 || record[2] != b' ' {
            continue;
        }
        let x = record[0] as char;
        let y = record[1] as char;
        let orig_path = if matches!(x, 'R' | 'C') || matches!(y, 'R' | 'C') {
            parts.next().map(bytes_to_path_buf)
        } else {
            None
        };
        if let Some(entry) = build_porcelain_entry(repo_root, x, y, &record[3..], orig_path) {
            entries.push(entry);
        }
    }
    entries
}

fn split_exact_fields<const N: usize>(record: &[u8]) -> Option<[&[u8]; N]> {
    let mut iter = record.splitn(N, |&b| b == b' ');
    let mut out: [&[u8]; N] = [&[]; N];
    for slot in &mut out {
        *slot = iter.next()?;
    }
    Some(out)
}

fn decode_porcelain_v2_xy(xy: &[u8]) -> Option<(char, char)> {
    if xy.len() != 2 {
        return None;
    }
    let map = |b: u8| if b == b'.' { ' ' } else { b as char };
    Some((map(xy[0]), map(xy[1])))
}

/// Parses `git status --porcelain=v2 -z` output, skipping tracked `160000`
/// gitlink (submodule) records directly from embedded HEAD/index/stage modes
/// while retaining untracked regular files (including when one occupies the
/// path of a staged-deleted gitlink).
pub(super) fn parse_porcelain_v2_z(repo_root: &Path, raw: &[u8]) -> Vec<GitEntry> {
    let mut entries = Vec::new();
    let mut parts = raw.split(|&b| b == 0);
    while let Some(record) = parts.next() {
        let Some(&tag) = record.first() else {
            continue;
        };
        if record.get(1) != Some(&b' ') {
            continue;
        }
        let (x, y, raw_path, orig_path) = match tag {
            b'1' => {
                // `1 <XY> <sub> <mH> <mI> <mW> <hH> <hI> <path>`
                let Some(f) = split_exact_fields::<9>(record) else {
                    continue;
                };
                if f[3] == b"160000" || f[4] == b"160000" {
                    continue;
                }
                let Some((x, y)) = decode_porcelain_v2_xy(f[1]) else {
                    continue;
                };
                (x, y, f[8], None)
            }
            b'2' => {
                // `2 <XY> <sub> <mH> <mI> <mW> <hH> <hI> <X><score> <path>\0<origPath>`
                // Consume `origPath` before skipping or rejecting so the NUL stream stays aligned.
                let orig = parts.next();
                let Some(f) = split_exact_fields::<10>(record) else {
                    continue;
                };
                if f[3] == b"160000" || f[4] == b"160000" {
                    continue;
                }
                let Some((x, y)) = decode_porcelain_v2_xy(f[1]) else {
                    continue;
                };
                (x, y, f[9], orig.map(bytes_to_path_buf))
            }
            b'u' => {
                // `u <XY> <sub> <m1> <m2> <m3> <mW> <h1> <h2> <h3> <path>`
                let Some(f) = split_exact_fields::<11>(record) else {
                    continue;
                };
                if f[3] == b"160000" || f[4] == b"160000" || f[5] == b"160000" {
                    continue;
                }
                let Some((x, y)) = decode_porcelain_v2_xy(f[1]) else {
                    continue;
                };
                (x, y, f[10], None)
            }
            b'?' => ('?', '?', &record[2..], None),
            _ => continue,
        };
        if let Some(entry) = build_porcelain_entry(repo_root, x, y, raw_path, orig_path) {
            entries.push(entry);
        }
    }
    entries
}

#[cfg(test)]
pub fn parse_diff_raw_z(repo_root: &Path, tree_prefix: &Path, raw: &[u8]) -> Vec<GitEntry> {
    parse_diff_raw_z_checked(repo_root, tree_prefix, raw).unwrap_or_default()
}

pub(super) fn parse_diff_raw_z_checked(
    repo_root: &Path,
    tree_prefix: &Path,
    raw: &[u8],
) -> Result<Vec<GitEntry>, String> {
    let mut entries: Vec<GitEntry> = Vec::new();
    let mut seen_by_rel: HashMap<PathBuf, usize> = HashMap::new();
    let mut parts: Vec<&[u8]> = raw.split(|&b| b == 0).collect();
    if parts.last().is_some_and(|p| p.is_empty()) {
        parts.pop();
    }

    let push_dedup = |entries: &mut Vec<GitEntry>,
                      seen: &mut HashMap<PathBuf, usize>,
                      entry: GitEntry| {
        if let Some(&existing_idx) = seen.get(&entry.rel_path) {
            // `git diff --raw` emits both `U` and `M` for unmerged files; keep the `Conflicted` record.
            if entry.kind == GitStatusKind::Conflicted {
                entries[existing_idx] = entry;
            }
            return;
        }
        seen.insert(entry.rel_path.clone(), entries.len());
        entries.push(entry);
    };

    let mut i = 0usize;
    while i < parts.len() {
        let meta = parts[i];
        if meta.is_empty() {
            i += 1;
            continue;
        }
        let meta_str = String::from_utf8_lossy(meta);
        let Some(rest) = meta_str.strip_prefix(':') else {
            return Err(format!(
                "Unexpected git diff --raw output record: '{}'",
                meta_str.trim()
            ));
        };
        if rest.starts_with(':') {
            return Err("Combined diffs are not supported.".into());
        }
        let fields: Vec<&str> = rest.split_whitespace().collect();
        if fields.len() != 5 {
            return Err(if fields.len() > 5 {
                "Combined diffs are not supported.".into()
            } else {
                format!("Malformed git diff --raw header: '{}'", meta_str.trim())
            });
        }
        let is_submodule = fields[0] == "160000" || fields[1] == "160000";
        let right_is_symlink = fields[1] == "120000";
        let status = fields[4];

        let make_tree_path = |rel: &Path| {
            if tree_prefix.as_os_str().is_empty() {
                rel.to_path_buf()
            } else {
                tree_prefix.join(rel)
            }
        };

        if status.starts_with('R') || status.starts_with('C') {
            if i + 2 >= parts.len() {
                return Err("Truncated rename/copy record in git diff --raw output.".into());
            }
            if !is_submodule {
                let orig_path = bytes_to_path_buf(parts[i + 1]);
                let rel_path = bytes_to_path_buf(parts[i + 2]);
                let similarity = status[1..].parse::<u8>().ok();
                let is_rename = status.starts_with('R');
                let status_code = match similarity {
                    Some(pct) => format!("{}{pct}", if is_rename { 'R' } else { 'C' }),
                    None => status.to_owned(),
                };
                push_dedup(
                    &mut entries,
                    &mut seen_by_rel,
                    GitEntry {
                        repo_root: repo_root.to_path_buf(),
                        tree_path: make_tree_path(&rel_path),
                        rel_path,
                        orig_path: Some(orig_path),
                        status_code,
                        similarity,
                        kind: if is_rename {
                            GitStatusKind::Renamed
                        } else {
                            GitStatusKind::Copied
                        },
                        left_present: true,
                        right_present: true,
                        right_is_symlink,
                    },
                );
            }
            i += 3;
        } else {
            if i + 1 >= parts.len() {
                return Err("Truncated file record in git diff --raw output.".into());
            }
            if !is_submodule {
                let rel_path = bytes_to_path_buf(parts[i + 1]);
                let (kind, left_present, right_present) = if status == "D" {
                    (GitStatusKind::Deleted, true, false)
                } else if status == "A" {
                    (GitStatusKind::Added, false, true)
                } else if status == "U" {
                    (GitStatusKind::Conflicted, true, true)
                } else if status.starts_with('M') || status == "T" {
                    (GitStatusKind::Modified, true, true)
                } else {
                    (GitStatusKind::Other, true, true)
                };
                push_dedup(
                    &mut entries,
                    &mut seen_by_rel,
                    GitEntry {
                        repo_root: repo_root.to_path_buf(),
                        tree_path: make_tree_path(&rel_path),
                        rel_path,
                        orig_path: None,
                        status_code: status.to_owned(),
                        similarity: None,
                        kind,
                        left_present,
                        right_present,
                        right_is_symlink,
                    },
                );
            }
            i += 2;
        }
    }
    Ok(entries)
}

fn insert_numstat_delta(
    out: &mut HashMap<PathBuf, FileLineDelta>,
    rel_path: PathBuf,
    delta: FileLineDelta,
) {
    // `git diff --numstat` can emit both an unmerged `0\t0` record and a real
    // working-tree delta record for the same conflicted path; prefer non-zero
    // or binary deltas regardless of order.
    let is_zero = matches!(
        delta,
        FileLineDelta::Lines {
            added: 0,
            removed: 0
        }
    );
    if is_zero && out.contains_key(&rel_path) {
        return;
    }
    out.insert(rel_path, delta);
}

/// Parses `git diff -z --numstat` output into a map keyed by destination
/// repository-relative path. Handles binary records (`-\t-`), rename/copy
/// records (`<add>\t<del>\t\0<old>\0<new>\0`), paths containing tabs, and
/// non-UTF-8 Unix path bytes.
pub(super) fn parse_diff_numstat_z(raw: &[u8]) -> HashMap<PathBuf, FileLineDelta> {
    let mut out: HashMap<PathBuf, FileLineDelta> = HashMap::new();
    let mut parts = raw.split(|&b| b == 0);
    while let Some(record) = parts.next() {
        if record.is_empty() {
            continue;
        }
        let mut fields = record.splitn(3, |&b| b == b'\t');
        let (Some(add_bytes), Some(del_bytes), Some(path_bytes)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        // Consume the two following NUL-delimited path tokens for renames/copies
        // before validating counts so malformed counts cannot desync the stream.
        let rel_path = if path_bytes.is_empty() {
            let Some(_old_path) = parts.next() else {
                break;
            };
            let Some(new_path) = parts.next() else {
                break;
            };
            if new_path.is_empty() {
                continue;
            }
            bytes_to_path_buf(new_path)
        } else {
            bytes_to_path_buf(path_bytes)
        };
        let delta = if add_bytes == b"-" && del_bytes == b"-" {
            FileLineDelta::Binary
        } else {
            let (Ok(add_str), Ok(del_str)) = (
                std::str::from_utf8(add_bytes),
                std::str::from_utf8(del_bytes),
            ) else {
                continue;
            };
            let (Ok(added), Ok(removed)) = (add_str.parse::<usize>(), del_str.parse::<usize>())
            else {
                continue;
            };
            FileLineDelta::Lines { added, removed }
        };
        insert_numstat_delta(&mut out, rel_path, delta);
    }
    out
}

fn classify_codes(x: char, y: char) -> GitStatusKind {
    match (x, y) {
        ('?', '?') => GitStatusKind::Untracked,
        ('U', _) | (_, 'U') | ('A', 'A') | ('D', 'D') => GitStatusKind::Conflicted,
        ('R', _) | (_, 'R') => GitStatusKind::Renamed,
        ('C', _) | (_, 'C') => GitStatusKind::Copied,
        ('A', _) | (_, 'A') => GitStatusKind::Added,
        ('D', _) | (_, 'D') => GitStatusKind::Deleted,
        ('M', _) | (_, 'M') | ('T', _) | (_, 'T') => GitStatusKind::Modified,
        _ => GitStatusKind::Other,
    }
}

