use std::fs;
use std::time::{Duration, Instant};

use super::*;
use super::actions::same_file_on_disk;
use super::cli::parse_git_diff_args;
use super::lfs::{
    finish_stderr, has_custom_ssh_command, has_custom_ssh_in_config_z, spawn_stderr_collector,
    summarize_lfs_fetch_stderr, trim_tail_to_cap,
};
use super::parse::{parse_diff_raw_z_checked, parse_porcelain_v2_z};

fn init_temp_repo() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        let st = Command::new("git")
            .env("LC_ALL", "C")
            .arg("-C")
            .arg(dir.path())
            .args(args)
            .status()
            .expect("git must be installed");
        assert!(st.success(), "git {args:?} failed");
    };
    run(&["init", "-q"]);
    run(&["config", "user.email", "test@example.com"]);
    run(&["config", "user.name", "Test"]);
    dir
}

fn run_git(dir: &Path, args: &[&str]) {
    let st = Command::new("git")
        .env("LC_ALL", "C")
        .arg("-C")
        .arg(dir)
        .args(args)
        .status()
        .expect("git must be installed");
    assert!(st.success(), "git {args:?} failed");
}

#[test]
fn parses_porcelain_v1_nul_records() {
    let root = Path::new("/repo");
    let raw = b" M src/lib.rs\0R  new name.rs\0old name.rs\0?? untracked.txt\0UU conflict.rs\0 D gone.rs\0";
    let entries = parse_porcelain_z(root, raw);
    assert_eq!(entries.len(), 5);
    assert_eq!(entries[0].kind, GitStatusKind::Modified);
    assert_eq!(entries[0].rel_path, PathBuf::from("src/lib.rs"));
    assert!(entries[0].left_present && entries[0].right_present);
    assert_eq!(entries[1].kind, GitStatusKind::Renamed);
    assert_eq!(entries[1].rel_path, PathBuf::from("new name.rs"));
    assert_eq!(
        entries[1].orig_path.as_deref(),
        Some(Path::new("old name.rs"))
    );
    assert_eq!(entries[2].kind, GitStatusKind::Untracked);
    assert!(!entries[2].left_present && entries[2].right_present);
    assert_eq!(entries[3].kind, GitStatusKind::Conflicted);
    assert_eq!(entries[4].kind, GitStatusKind::Deleted);
    assert!(entries[4].left_present && !entries[4].right_present);
}

#[test]
fn resolve_header_summary_abbreviates_hash_when_core_abbrev_is_40() {
    let dir = init_temp_repo();
    fs::write(dir.path().join("a.txt"), "hello\n").unwrap();
    run_git(dir.path(), &["add", "a.txt"]);
    run_git(dir.path(), &["commit", "-q", "-m", "subject line"]);
    run_git(dir.path(), &["config", "core.abbrev", "40"]);
    let full = String::from_utf8(
        Command::new("git")
            .env("LC_ALL", "C")
            .arg("-C")
            .arg(dir.path())
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    let full = full.trim();
    let req = GitDiffRequest {
        repo_root: dir.path().to_path_buf(),
        left: GitSide::Tree {
            rev: EMPTY_TREE_SHA.to_owned(),
            label: "empty".to_owned(),
        },
        right: GitSide::Tree {
            rev: full.to_owned(),
            label: "HEAD".to_owned(),
        },
        mode: GitDiffMode::Status,
    };
    let summary = resolve_header_summary(&req, &LfsCancelToken::new()).unwrap();
    assert_eq!(summary, format!("{} subject line", &full[..8]));
}

#[test]
fn parses_diff_raw_z_with_renames_copies_and_skips_submodules() {
    let root = Path::new("/repo");
    let raw = concat!(
        ":100644 100644 111 222 M\0src/a.rs\0",
        ":100644 100644 111 222 R095\0src/old.rs\0src/new.rs\0",
        ":100644 100644 111 222 C100\0src/base.rs\0src/copy.rs\0",
        ":160000 160000 111 222 M\0sub/mod\0",
        ":000000 100644 000 333 A\0added.txt\0",
        ":100644 000000 111 000 D\0deleted.txt\0",
    )
    .as_bytes();
    let entries = parse_diff_raw_z(root, Path::new(""), raw);
    assert_eq!(entries.len(), 5);
    assert_eq!(entries[0].kind, GitStatusKind::Modified);
    assert_eq!(entries[1].kind, GitStatusKind::Renamed);
    assert_eq!(entries[1].similarity, Some(95));
    assert_eq!(entries[1].orig_path.as_deref(), Some(Path::new("src/old.rs")));
    assert_eq!(entries[1].rel_path, PathBuf::from("src/new.rs"));
    assert_eq!(entries[1].tree_leaf_label("new.rs"), "new.rs (<- old.rs)");
    assert_eq!(entries[2].kind, GitStatusKind::Copied);
    assert_eq!(entries[2].similarity, Some(100));
    assert!(!entries[2].can_revert(&GitSide::Index));
    assert_eq!(entries[3].kind, GitStatusKind::Added);
    assert!(!entries[3].left_present && entries[3].right_present);
    assert_eq!(entries[4].kind, GitStatusKind::Deleted);
    assert!(entries[4].left_present && !entries[4].right_present);
}

#[test]
fn deduplicates_unmerged_u_and_m_records_and_disables_index_revert_for_conflicts() {
    let root = Path::new("/repo");
    let raw = concat!(
        ":000000 100644 000 000 U\0conflict.rs\0",
        ":100644 100644 111 000 M\0conflict.rs\0",
    )
    .as_bytes();
    let entries = parse_diff_raw_z(root, Path::new(""), raw);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].kind, GitStatusKind::Conflicted);
    assert!(!entries[0].can_revert(&GitSide::Index));
    assert!(entries[0].can_revert(&GitSide::Tree {
        rev: "HEAD".into(),
        label: "HEAD".into(),
    }));
}

#[test]
fn builds_and_filters_git_tree_with_subdirectories() {
    let root = PathBuf::from("/repo");
    let entries = vec![
        GitEntry {
            repo_root: root.clone(),
            tree_path: PathBuf::from("src/a.rs"),
            rel_path: PathBuf::from("src/a.rs"),
            orig_path: None,
            status_code: "M".into(),
            similarity: None,
            kind: GitStatusKind::Modified,
            left_present: true,
            right_present: true,
            right_is_symlink: false,
        },
        GitEntry {
            repo_root: root.clone(),
            tree_path: PathBuf::from("src/nested/b.rs"),
            rel_path: PathBuf::from("src/nested/b.rs"),
            orig_path: None,
            status_code: "??".into(),
            similarity: None,
            kind: GitStatusKind::Untracked,
            left_present: false,
            right_present: true,
            right_is_symlink: false,
        },
        GitEntry {
            repo_root: root,
            tree_path: PathBuf::from("README.md"),
            rel_path: PathBuf::from("README.md"),
            orig_path: None,
            status_code: "D".into(),
            similarity: None,
            kind: GitStatusKind::Deleted,
            left_present: true,
            right_present: false,
            right_is_symlink: false,
        },
    ];
    let tree = build_git_tree(&entries);
    // Directories sort before files.
    assert_eq!(tree.len(), 2);
    assert!(tree[0].is_dir);
    assert_eq!(tree[0].name, "src");
    assert_eq!(tree[1].name, "README.md");

    let mut expanded = HashSet::new();
    collect_initial_expanded_dirs(&tree, &mut expanded);
    let filter = GitTreeFilter {
        show_modified: true,
        show_added: true,
        show_deleted: true,
        show_conflicted: true,
        query: "",
    };
    let rows = flatten_git_tree(&tree, &entries, &expanded, &filter);
    assert_eq!(rows.len(), 5);

    let only_untracked = GitTreeFilter {
        show_modified: false,
        show_added: true,
        show_deleted: false,
        show_conflicted: false,
        query: "",
    };
    let matched = collect_matching_dir_entries(&tree, &entries, Path::new("src"), &only_untracked);
    assert_eq!(matched, vec![1]);
}

#[test]
fn diff_revisions_untracked_revert_and_safe_delete_end_to_end() {
    let dir = init_temp_repo();
    let root = dir.path();

    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/keep.txt"), "keep\n").unwrap();
    fs::write(root.join("src/edit.txt"), "v1\n").unwrap();
    fs::write(root.join("src/rename_me.txt"), "rename content line 1\nline 2\nline 3\n").unwrap();
    run_git(root, &["add", "."]);
    run_git(root, &["commit", "-q", "-m", "initial"]);

    // Stage a modification, stage a rename, and add an untracked file.
    fs::write(root.join("src/edit.txt"), "v2-staged\n").unwrap();
    run_git(root, &["add", "src/edit.txt"]);
    run_git(root, &["mv", "src/rename_me.txt", "src/renamed.txt"]);
    fs::write(root.join("src/untracked.txt"), "brand new\n").unwrap();

    let req = GitDiffRequest::from_diff_cli(
        root.to_path_buf(),
        vec![OsString::from("HEAD")],
        true,
        false,
        false,
    )
    .unwrap();
    assert_eq!(req.left.label(), "HEAD");
    assert!(req.right.is_worktree());

    let entries = run_git_scan(&req).unwrap();
    assert!(entries.iter().any(|e| e.rel_path == Path::new("src/edit.txt") && e.kind == GitStatusKind::Modified));
    assert!(entries.iter().any(|e| e.rel_path == Path::new("src/renamed.txt") && e.kind == GitStatusKind::Renamed));
    assert!(entries.iter().any(|e| e.rel_path == Path::new("src/untracked.txt") && e.kind == GitStatusKind::Untracked));

    // Revert both edit.txt and renamed.txt back to HEAD (index + worktree).
    let to_revert: Vec<&GitEntry> = entries
        .iter()
        .filter(|e| e.can_revert(&req.left))
        .collect();
    let reverted = revert_entries(&req.left, &to_revert).unwrap();
    assert_eq!(reverted, 2);
    assert_eq!(fs::read_to_string(root.join("src/edit.txt")).unwrap(), "v1\n");
    assert!(root.join("src/rename_me.txt").exists());
    assert!(!root.join("src/renamed.txt").exists());

    // Safe delete: deleting the untracked entry under src/ must NOT remove src/keep.txt.
    let to_delete: Vec<&GitEntry> = entries
        .iter()
        .filter(|e| e.rel_path == Path::new("src/untracked.txt"))
        .collect();
    assert_eq!(delete_worktree_entries(&to_delete).unwrap(), 1);
    assert!(!root.join("src/untracked.txt").exists());
    assert!(root.join("src/keep.txt").exists());

    // Safe delete must refuse to recursively remove directories.
    let dir_entry = GitEntry {
        repo_root: root.to_path_buf(),
        tree_path: PathBuf::from("src"),
        rel_path: PathBuf::from("src"),
        orig_path: None,
        status_code: "M".into(),
        similarity: None,
        kind: GitStatusKind::Modified,
        left_present: true,
        right_present: true,
        right_is_symlink: false,
    };
    assert!(delete_worktree_entries(&[&dir_entry]).is_err());
    assert!(root.join("src/keep.txt").exists());

    // Repository should now be completely clean (both index and worktree).
    let after = run_git_scan(&req).unwrap();
    assert!(after.is_empty(), "expected clean repo, got {after:?}");

    // Running `--include-untracked` from a subdirectory without pathspecs still finds
    // untracked files at repo root, and `..` is treated as a pathspec (not HEAD..HEAD).
    fs::write(root.join("root_untracked.txt"), "root\n").unwrap();
    let sub_req = GitDiffRequest::from_diff_cli(
        root.join("src"),
        vec![OsString::from("HEAD")],
        true,
        false,
        false,
    )
    .unwrap();
    let sub_entries = run_git_scan(&sub_req).unwrap();
    assert!(sub_entries
        .iter()
        .any(|e| e.rel_path == Path::new("root_untracked.txt")));

    let dotdot_req = GitDiffRequest::from_diff_cli(
        root.join("src"),
        vec![OsString::from("..")],
        false,
        false,
        false,
    )
    .unwrap();
    assert_eq!(dotdot_req.left, GitSide::Index);
    assert_eq!(dotdot_req.right, GitSide::Worktree);
}

#[test]
fn commit_range_diff_resolves_two_trees_and_rejects_cached_range() {
    let dir = init_temp_repo();
    let root = dir.path();
    fs::write(root.join("a.txt"), "one\n").unwrap();
    run_git(root, &["add", "a.txt"]);
    run_git(root, &["commit", "-q", "-m", "c1"]);
    fs::write(root.join("a.txt"), "two\n").unwrap();
    run_git(root, &["add", "a.txt"]);
    run_git(root, &["commit", "-q", "-m", "c2"]);

    let req = GitDiffRequest::from_diff_cli(
        root.to_path_buf(),
        vec![OsString::from("HEAD^..HEAD")],
        false,
        false,
        false,
    )
    .unwrap();
    assert!(!req.right.is_worktree());
    let entries = run_git_scan(&req).unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].rel_path, PathBuf::from("a.txt"));

    let err = GitDiffRequest::from_diff_cli(
        root.to_path_buf(),
        vec![OsString::from("--cached"), OsString::from("HEAD^..HEAD")],
        false,
        false,
        false,
    );
    assert!(err.is_err());
}

#[cfg(unix)]
#[test]
fn preserves_non_utf8_git_paths_and_reads_blobs_with_c_locale() {
    use std::os::unix::ffi::OsStrExt;

    let raw = b" M dir/bad\xffname.txt\0R  new\xfe.txt\0old\xfd.txt\0";
    let entries = parse_porcelain_z(Path::new("/repo"), raw);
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

    let dir = init_temp_repo();
    let non_utf8_rel = Path::new(OsStr::from_bytes(b"file_\xff.txt"));
    let full = dir.path().join(non_utf8_rel);
    fs::write(&full, b"v1\n").unwrap();
    let add_st = Command::new("git")
        .env("LC_ALL", "C")
        .arg("-C")
        .arg(dir.path())
        .arg("add")
        .arg(non_utf8_rel)
        .status()
        .unwrap();
    assert!(add_st.success());
    run_git(dir.path(), &["commit", "-q", "-m", "init"]);

    fs::write(&full, b"v2\n").unwrap();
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
    let missing_index_spec = git_blob_spec(":", Path::new("never_existed.txt"));
    assert_eq!(read_git_blob(dir.path(), &missing_index_spec).unwrap(), None);
}

#[test]
fn handles_non_ascii_dashed_args_and_du_dd_porcelain_left_presence() {
    let root = Path::new("/repo");
    // Must not panic when a dashed argument has a multi-byte UTF-8 character right after '-'.
    let parsed = parse_git_diff_args(root, &[OsString::from("-ä")]);
    assert!(parsed.revisions.is_empty());

    let raw = b"DU deleted_by_us.txt\0DD deleted_by_both.txt\0UD deleted_by_them.txt\0AU added_by_us.txt\0AA added_by_both.txt\0UA added_by_them.txt\0";
    let entries = parse_porcelain_z(root, raw);
    assert_eq!(entries.len(), 6);
    assert!(!entries[0].left_present && entries[0].right_present);
    assert!(!entries[1].left_present && !entries[1].right_present);
    assert!(entries[2].left_present && entries[2].right_present);
    assert!(entries[3].left_present && entries[3].right_present);
    assert!(entries[4].left_present && entries[4].right_present);
    assert!(!entries[5].left_present && entries[5].right_present);
    let head = GitSide::Tree {
        rev: "HEAD".into(),
        label: "HEAD".into(),
    };
    assert!(entries[0].can_delete() && !entries[0].can_revert(&head));
    assert!(entries[3].can_revert(&head));
    assert!(entries[4].can_revert(&head));
    assert!(!entries[5].can_revert(&head));
}

#[test]
fn diff_ignores_diff_relative_config_and_rejects_relative_flag() {
    let dir = init_temp_repo();
    let root = dir.path();
    run_git(root, &["config", "diff.relative", "true"]);

    fs::create_dir_all(root.join("sub")).unwrap();
    fs::write(root.join("a.txt"), "root v1\n").unwrap();
    fs::write(root.join("sub/a.txt"), "sub v1\n").unwrap();
    run_git(root, &["add", "."]);
    run_git(root, &["commit", "-q", "-m", "initial"]);

    fs::write(root.join("sub/a.txt"), "sub v2\n").unwrap();

    let req = GitDiffRequest::from_diff_cli(root.join("sub"), vec![], false, false, false)
        .unwrap();
    let entries = run_git_scan(&req).unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].rel_path, Path::new("sub/a.txt"));

    // Modifying root/a.txt too should still scope to `sub/a.txt` with `-- .`,
    // while keeping `rel_path` relative to repo root (`sub/a.txt`).
    fs::write(root.join("a.txt"), "root v2\n").unwrap();
    let scoped_req = GitDiffRequest::from_diff_cli(
        root.join("sub"),
        vec![OsString::from("--"), OsString::from(".")],
        false,
        false,
        false,
    )
    .unwrap();
    let scoped_entries = run_git_scan(&scoped_req).unwrap();
    assert_eq!(scoped_entries.len(), 1);
    assert_eq!(scoped_entries[0].rel_path, Path::new("sub/a.txt"));

    // Bare pathspecs without `--` (such as `.` or `HEAD sub/a.txt`) must also work.
    let bare_dot_req = GitDiffRequest::from_diff_cli(
        root.join("sub"),
        vec![OsString::from(".")],
        false,
        false,
        false,
    )
    .unwrap();
    let bare_dot_entries = run_git_scan(&bare_dot_req).unwrap();
    assert_eq!(bare_dot_entries.len(), 1);
    assert_eq!(bare_dot_entries[0].rel_path, Path::new("sub/a.txt"));

    let rev_and_path_req = GitDiffRequest::from_diff_cli(
        root.to_path_buf(),
        vec![OsString::from("HEAD"), OsString::from("sub/a.txt")],
        false,
        false,
        false,
    )
    .unwrap();
    let rev_and_path_entries = run_git_scan(&rev_and_path_req).unwrap();
    assert_eq!(rev_and_path_entries.len(), 1);
    assert_eq!(rev_and_path_entries[0].rel_path, Path::new("sub/a.txt"));

    assert!(GitDiffRequest::from_diff_cli(
        root.to_path_buf(),
        vec![OsString::from("--relative")],
        false,
        false,
        false,
    )
    .is_err());
    assert!(GitDiffRequest::from_diff_cli(
        root.to_path_buf(),
        vec![OsString::from("--relative=sub")],
        false,
        false,
        false,
    )
    .is_err());
}

#[test]
fn diff_cli_rejects_incompatible_flags_and_accepts_regex_option_values() {
    let dir = init_temp_repo();
    let root = dir.path();
    fs::write(root.join("a.txt"), "one\n").unwrap();
    run_git(root, &["add", "a.txt"]);
    run_git(root, &["commit", "-q", "-m", "initial"]);

    let rejected = [
        vec!["--name-only"],
        vec!["--name-status"],
        vec!["--stat"],
        vec!["--stat=80"],
        vec!["-p"],
        vec!["-wp"],
        vec!["--output=out.patch"],
        vec!["--quiet"],
        vec!["--exit-code"],
        vec!["-s"],
        vec!["--no-patch"],
        vec!["-U3"],
        vec!["-X"],
        vec!["--ours"],
        vec!["-2"],
        vec!["-R"],
        vec!["-wR"],
        vec!["--merge-base"],
        vec!["--no-index"],
        vec!["--remerge-diff"],
        vec!["--line-prefix", "PFX"],
        vec!["--line-prefix=PFX"],
    ];
    for args in rejected {
        let os_args: Vec<OsString> = args.iter().map(OsString::from).collect();
        assert!(
            GitDiffRequest::from_diff_cli(root.to_path_buf(), os_args, false, false, false)
                .is_err(),
            "expected {args:?} to be rejected"
        );
    }

    let accepted = [
        vec!["-I", "foo.*", "HEAD"],
        vec!["-Ifoo.*", "HEAD"],
        vec!["--ignore-matching-lines", "foo.*", "HEAD"],
        vec!["-S", "-R", "HEAD"],
        vec!["-wSstruct", "HEAD"],
        vec!["-wI", "--stat", "HEAD"],
    ];
    for args in accepted {
        let os_args: Vec<OsString> = args.iter().map(OsString::from).collect();
        assert!(
            GitDiffRequest::from_diff_cli(root.to_path_buf(), os_args, false, false, false)
                .is_ok(),
            "expected {args:?} to be accepted"
        );
    }

    let wi_req = GitDiffRequest::from_diff_cli(
        root.to_path_buf(),
        vec![
            OsString::from("-wI"),
            OsString::from("--stat"),
            OsString::from("HEAD"),
        ],
        false,
        false,
        false,
    )
    .unwrap();
    assert_eq!(
        wi_req.left,
        GitSide::Tree {
            rev: "HEAD".into(),
            label: "HEAD".into(),
        }
    );
    assert_eq!(wi_req.right, GitSide::Worktree);
    match wi_req.mode {
        GitDiffMode::Diff { pathspecs, .. } => assert!(pathspecs.is_empty()),
        other => panic!("expected Diff mode, got {other:?}"),
    }
}

#[test]
fn read_git_blob_distinguishes_invalid_rev_missing_path_and_unborn_head() {
    let dir = init_temp_repo();
    let root = dir.path();
    fs::write(root.join("a.txt"), "hello\n").unwrap();
    run_git(root, &["add", "a.txt"]);
    run_git(root, &["commit", "-q", "-m", "initial"]);

    assert!(read_git_blob(root, OsStr::new("nonexistent_rev_xyz:a.txt")).is_err());
    assert_eq!(
        read_git_blob(root, OsStr::new("HEAD:never_existed.txt")).unwrap(),
        None
    );

    let unborn = init_temp_repo();
    assert_eq!(
        read_git_blob(unborn.path(), OsStr::new("HEAD:a.txt")).unwrap(),
        None
    );
}

#[test]
fn status_omits_staged_and_dirty_submodules() {
    let sub_src = init_temp_repo();
    fs::write(sub_src.path().join("sub.txt"), "sub v1\n").unwrap();
    run_git(sub_src.path(), &["add", "sub.txt"]);
    run_git(sub_src.path(), &["commit", "-q", "-m", "sub init"]);

    let parent = init_temp_repo();
    let root = parent.path();
    fs::write(root.join("main.txt"), "main v1\n").unwrap();
    run_git(root, &["add", "main.txt"]);
    run_git(root, &["commit", "-q", "-m", "parent init"]);

    let sub_url = sub_src.path().to_str().unwrap().to_owned();
    run_git(
        root,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            &sub_url,
            "submod",
        ],
    );
    fs::write(root.join("normal_added.txt"), "added\n").unwrap();

    let staged_entries = run_git_status(root).unwrap();
    assert!(!staged_entries.iter().any(|e| e.rel_path == Path::new("submod")));
    assert!(staged_entries
        .iter()
        .any(|e| e.rel_path == Path::new("normal_added.txt")));

    run_git(root, &["commit", "-q", "-m", "add submod"]);

    // Dirty both the submodule working tree and a normal tracked file.
    fs::write(root.join("submod/sub.txt"), "sub v2\n").unwrap();
    fs::write(root.join("main.txt"), "main v2\n").unwrap();

    let dirty_entries = run_git_status(root).unwrap();
    assert!(!dirty_entries.iter().any(|e| e.rel_path == Path::new("submod")));
    assert!(dirty_entries
        .iter()
        .any(|e| e.rel_path == Path::new("main.txt")));
}

#[test]
fn parse_porcelain_z_keeps_deleted_file_replaced_by_untracked_dir() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("gone_file")).unwrap();

    let entries = parse_porcelain_z(root, b" D gone_file\0");
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].kind, GitStatusKind::Deleted);
    assert_eq!(entries[0].rel_path, Path::new("gone_file"));
}

#[test]
fn parse_diff_raw_z_tracks_right_side_symlink_mode() {
    let raw = concat!(
        ":100644 100644 1111111 2222222 M\0reg.txt\0",
        ":000000 120000 0000000 3333333 A\0new_link\0",
        ":100644 120000 4444444 5555555 T\0reg_to_link\0",
        ":120000 100644 6666666 7777777 T\0link_to_reg\0",
        ":120000 120000 8888888 9999999 R100\0old_link\0renamed_link\0",
    );
    let entries = parse_diff_raw_z(Path::new("/repo"), Path::new(""), raw.as_bytes());
    assert_eq!(entries.len(), 5);
    assert!(!entries[0].right_is_symlink);
    assert!(entries[1].right_is_symlink);
    assert!(entries[2].right_is_symlink);
    assert!(!entries[3].right_is_symlink);
    assert!(entries[4].right_is_symlink);
}

#[test]
fn revert_uses_literal_pathspecs_and_git_command_strips_inherited_repo_env() {
    let cmd = git_command(Path::new("/tmp"));
    let envs: Vec<(&std::ffi::OsStr, Option<&std::ffi::OsStr>)> = cmd.get_envs().collect();
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_PREFIX",
    ] {
        assert!(
            envs.iter().any(|(k, v)| *k == key && v.is_none()),
            "git_command must env_remove {key}"
        );
    }

    let lit_cmd = git_literal_command(Path::new("/tmp"));
    let lit_envs: Vec<(&std::ffi::OsStr, Option<&std::ffi::OsStr>)> =
        lit_cmd.get_envs().collect();
    for key in [
        "GIT_GLOB_PATHSPECS",
        "GIT_NOGLOB_PATHSPECS",
        "GIT_ICASE_PATHSPECS",
    ] {
        assert!(
            lit_envs.iter().any(|(k, v)| *k == key && v.is_none()),
            "git_literal_command must env_remove {key}"
        );
    }
    assert!(
        lit_envs
            .iter()
            .any(|(k, v)| *k == "GIT_LITERAL_PATHSPECS" && *v == Some(std::ffi::OsStr::new("1"))),
        "git_literal_command must set GIT_LITERAL_PATHSPECS=1"
    );

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    run_git(root, &["init", "-q"]);
    run_git(root, &["config", "user.email", "test@example.com"]);
    run_git(root, &["config", "user.name", "Test"]);

    // `[id].txt` matches single-character filenames like `i.txt` when treated as a glob;
    // on Unix, `a*` also matches `abc`.
    fs::write(root.join("[id].txt"), "orig bracket\n").unwrap();
    fs::write(root.join("i.txt"), "orig i\n").unwrap();
    #[cfg(unix)]
    {
        fs::write(root.join("a*"), "orig star\n").unwrap();
        fs::write(root.join("abc"), "orig abc\n").unwrap();
    }
    run_git(root, &["add", "--", "."]);
    run_git(root, &["commit", "-q", "-m", "initial"]);

    fs::write(root.join("[id].txt"), "edited bracket\n").unwrap();
    fs::write(root.join("i.txt"), "edited i\n").unwrap();
    #[cfg(unix)]
    {
        fs::write(root.join("a*"), "edited star\n").unwrap();
        fs::write(root.join("abc"), "edited abc\n").unwrap();
    }

    let entries = run_git_status(root).unwrap();
    let targets: Vec<&GitEntry> = entries
        .iter()
        .filter(|e| {
            e.rel_path == Path::new("[id].txt")
                || (cfg!(unix) && e.rel_path == Path::new("a*"))
        })
        .collect();
    assert!(!targets.is_empty());

    let reverted = revert_entries(&GitSide::Index, &targets).unwrap();
    assert_eq!(reverted, targets.len());

    assert_eq!(fs::read_to_string(root.join("[id].txt")).unwrap(), "orig bracket\n");
    assert_eq!(
        fs::read_to_string(root.join("i.txt")).unwrap(),
        "edited i\n",
        "reverting '[id].txt' must not revert unrelated 'i.txt'"
    );
    #[cfg(unix)]
    {
        assert_eq!(fs::read_to_string(root.join("a*")).unwrap(), "orig star\n");
        assert_eq!(
            fs::read_to_string(root.join("abc")).unwrap(),
            "edited abc\n",
            "reverting 'a*' must not revert unrelated 'abc'"
        );
    }

    // Also test tree-revert of a staged rename whose destination contains glob syntax (`[x].txt`).
    run_git(root, &["mv", "--", "[id].txt", "[x].txt"]);
    fs::write(root.join("x.txt"), "orig x\n").unwrap();
    run_git(root, &["add", "--", "x.txt"]);
    let rename_entries = run_git_status(root).unwrap();
    let rename_entry = rename_entries
        .iter()
        .find(|e| e.rel_path == Path::new("[x].txt"))
        .expect("renamed [x].txt entry should exist");
    let head = GitSide::Tree {
        rev: "HEAD".into(),
        label: "HEAD".into(),
    };
    assert_eq!(revert_entries(&head, &[rename_entry]).unwrap(), 1);
    assert!(root.join("[id].txt").exists());
    assert!(!root.join("[x].txt").exists());
    // `x.txt` must still be staged in index (not removed by `git rm --cached -- [x].txt`).
    let after_entries = run_git_status(root).unwrap();
    assert!(
        after_entries
            .iter()
            .any(|e| e.rel_path == Path::new("x.txt") && e.kind == GitStatusKind::Added),
        "reverting rename to '[x].txt' must not unstage unrelated 'x.txt'"
    );
}

#[test]
fn parse_lfs_pointer_validates_spec_and_rejects_non_pointers() {
    let oid = "4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d17e2393";
    let standard = format!(
        "version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize 12345\n"
    );
    let parsed = parse_lfs_pointer(standard.as_bytes()).expect("valid v1 pointer");
    assert_eq!(parsed.oid, oid);
    assert_eq!(parsed.size, 12345);
    assert_eq!(parsed.short_oid(), "4d7a214614ab");

    // CRLF, missing trailing newline, legacy hawser URL, and extension keys are accepted.
    let crlf_ext = format!(
        "version https://hawser.github.com/spec/v1\r\next-0-foo bar\r\noid sha256:{oid}\r\nsize 0"
    );
    let parsed_ext = parse_lfs_pointer(crlf_ext.as_bytes()).expect("valid crlf ext pointer");
    assert_eq!(parsed_ext.oid, oid);
    assert_eq!(parsed_ext.size, 0);

    // Reject invalid payloads: wrong version, uppercase/short/traversal OID, signed size,
    // duplicate keys, trailing blank lines, oversized content, or arbitrary text.
    let invalid_cases = [
        "".to_owned(),
        "hello world\n".to_owned(),
        format!("version https://example.com/spec/v1\noid sha256:{oid}\nsize 10\n"),
        format!(
            "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize 10\n",
            oid.to_uppercase()
        ),
        format!("version https://git-lfs.github.com/spec/v1\noid sha256:{oid}0\nsize 10\n"),
        "version https://git-lfs.github.com/spec/v1\noid sha256:../../etc/passwd\nsize 10\n"
            .to_owned(),
        format!("version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize +10\n"),
        format!("version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\n"),
        format!(
            "version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\noid sha256:{oid}\nsize 10\n"
        ),
        format!(
            "version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize 10\n\n"
        ),
        format!(
            "version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize 10\nBadKey val\n"
        ),
        format!(
            "version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize 10\next-0-pad {}\n",
            "x".repeat(MAX_LFS_POINTER_BYTES)
        ),
    ];
    for bad in &invalid_cases {
        assert_eq!(
            parse_lfs_pointer(bad.as_bytes()),
            None,
            "expected rejection for: {bad:?}"
        );
    }
    assert_eq!(parse_lfs_pointer(&[0xff, 0xfe]), None);
}

#[test]
fn find_local_lfs_object_resolves_standard_worktree_custom_storage_and_alternates() {
    let dir = init_temp_repo();
    let root = dir.path();
    fs::write(root.join("seed.txt"), "seed\n").unwrap();
    run_git(root, &["add", "seed.txt"]);
    run_git(root, &["commit", "-q", "-m", "init"]);

    let oid1 = "1111111111111111111111111111111111111111111111111111111111111111";
    let ptr1 = LfsPointer {
        oid: oid1.into(),
        size: 11,
    };
    assert_eq!(find_local_lfs_object(root, &ptr1).unwrap(), None);

    let obj1 = root
        .join(".git")
        .join("lfs")
        .join("objects")
        .join(&oid1[0..2])
        .join(&oid1[2..4])
        .join(oid1);
    fs::create_dir_all(obj1.parent().unwrap()).unwrap();
    fs::write(&obj1, "from main!\n").unwrap();
    assert_eq!(
        find_local_lfs_object(root, &ptr1).unwrap().as_deref(),
        Some(obj1.as_path())
    );

    // Linked worktree resolves against the common git dir's LFS cache.
    let wt_parent = tempfile::tempdir().unwrap();
    let wt_dir = wt_parent.path().join("linked-wt");
    run_git(root, &["worktree", "add", "-q", wt_dir.to_str().unwrap(), "-b", "wt-branch"]);
    let found_from_wt = find_local_lfs_object(&wt_dir, &ptr1)
        .unwrap()
        .expect("linked worktree should find object in common git dir");
    assert_eq!(
        fs::canonicalize(&found_from_wt).unwrap(),
        fs::canonicalize(&obj1).unwrap()
    );

    // Relative `lfs.storage` resolves relative to common git dir (matching git-lfs).
    let oid2 = "2222222222222222222222222222222222222222222222222222222222222222";
    let ptr2 = LfsPointer {
        oid: oid2.into(),
        size: 8,
    };
    run_git(root, &["config", "lfs.storage", "custom_lfs"]);
    let obj2 = root
        .join(".git")
        .join("custom_lfs")
        .join("objects")
        .join(&oid2[0..2])
        .join(&oid2[2..4])
        .join(oid2);
    fs::create_dir_all(obj2.parent().unwrap()).unwrap();
    fs::write(&obj2, "custom!\n").unwrap();
    assert_eq!(
        find_local_lfs_object(root, &ptr2).unwrap().as_deref(),
        Some(obj2.as_path())
    );
    // Uncached in custom_lfs -> None (does not fall back to default `.git/lfs`).
    assert_eq!(find_local_lfs_object(root, &ptr1).unwrap(), None);

    // Alternate reference repo (`objects/info/alternates`) provides fallback LFS cache,
    // including C-quoted paths with spaces.
    let alt_parent = tempfile::tempdir().unwrap();
    let alt_repo_dir = alt_parent.path().join("alt repo");
    fs::create_dir_all(&alt_repo_dir).unwrap();
    run_git(&alt_repo_dir, &["init", "-q"]);
    let oid3 = "3333333333333333333333333333333333333333333333333333333333333333";
    let ptr3 = LfsPointer {
        oid: oid3.into(),
        size: 9,
    };
    let obj3 = alt_repo_dir
        .join(".git")
        .join("lfs")
        .join("objects")
        .join(&oid3[0..2])
        .join(&oid3[2..4])
        .join(oid3);
    fs::create_dir_all(obj3.parent().unwrap()).unwrap();
    fs::write(&obj3, "alt lfs!\n").unwrap();
    let alternates = root.join(".git").join("objects").join("info").join("alternates");
    fs::create_dir_all(alternates.parent().unwrap()).unwrap();
    let alt_objects_str = alt_repo_dir.join(".git").join("objects");
    let quoted_alt = alt_objects_str
        .to_string_lossy()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    fs::write(&alternates, format!("# comment\n\"{quoted_alt}\"\n")).unwrap();
    assert_eq!(
        find_local_lfs_object(root, &ptr3).unwrap().as_deref(),
        Some(obj3.as_path())
    );

    // Absolute `lfs.storage` resolves directly without joining onto `.git`.
    let abs_storage = tempfile::tempdir().unwrap();
    let oid4 = "4444444444444444444444444444444444444444444444444444444444444444";
    let ptr4 = LfsPointer {
        oid: oid4.into(),
        size: 4,
    };
    let obj4 = abs_storage
        .path()
        .join("objects")
        .join(&oid4[0..2])
        .join(&oid4[2..4])
        .join(oid4);
    fs::create_dir_all(obj4.parent().unwrap()).unwrap();
    fs::write(&obj4, "abs\n").unwrap();
    run_git(root, &["config", "lfs.storage", abs_storage.path().to_str().unwrap()]);
    assert_eq!(
        find_local_lfs_object(root, &ptr4).unwrap().as_deref(),
        Some(obj4.as_path())
    );

    // Submodule (`.git` gitfile pointing to `.git/modules/<name>`) resolves its own LFS store.
    let sub_src = init_temp_repo();
    fs::write(sub_src.path().join("sub.txt"), "sub\n").unwrap();
    run_git(sub_src.path(), &["add", "sub.txt"]);
    run_git(sub_src.path(), &["commit", "-q", "-m", "sub init"]);
    let super_repo = init_temp_repo();
    run_git(
        super_repo.path(),
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            sub_src.path().to_str().unwrap(),
            "libs/sub",
        ],
    );
    let sub_root = super_repo.path().join("libs/sub");
    let oid5 = "5555555555555555555555555555555555555555555555555555555555555555";
    let ptr5 = LfsPointer {
        oid: oid5.into(),
        size: 12,
    };
    let obj5 = super_repo
        .path()
        .join(".git")
        .join("modules")
        .join("libs/sub")
        .join("lfs")
        .join("objects")
        .join(&oid5[0..2])
        .join(&oid5[2..4])
        .join(oid5);
    fs::create_dir_all(obj5.parent().unwrap()).unwrap();
    fs::write(&obj5, "submodule!!\n").unwrap();
    let found_sub = find_local_lfs_object(&sub_root, &ptr5)
        .unwrap()
        .expect("submodule should find object in .git/modules/<name>/lfs/objects");
    assert_eq!(
        fs::canonicalize(&found_sub).unwrap(),
        fs::canonicalize(&obj5).unwrap()
    );
}

#[test]
fn fetch_local_lfs_object_handles_cancel_stderr_summary_and_local_remote() {
    let dir = init_temp_repo();
    let root = dir.path();

    // Pre-cancelled token returns Cancelled without spawning git.
    let cancelled = LfsCancelToken::new();
    cancelled.cancel();
    let valid_ptr = LfsPointer {
        oid: "a".repeat(64),
        size: 10,
    };
    assert_eq!(
        fetch_local_lfs_object(root, &valid_ptr, &cancelled),
        Err(LfsFetchError::Cancelled)
    );

    // Invalid OID fails immediately.
    let active = LfsCancelToken::new();
    let bad_ptr = LfsPointer {
        oid: "../bad".into(),
        size: 10,
    };
    assert!(matches!(
        fetch_local_lfs_object(root, &bad_ptr, &active),
        Err(LfsFetchError::Failed(_))
    ));

    // Rolling tail cap preserves trailing error lines, aligns to a line boundary so
    // chopped progress lines are never mistaken for errors, and preserves single huge lines.
    let noisy = format!("{}TAIL_ERROR_LINE\n", "x".repeat(500));
    let collector = spawn_stderr_collector(io::Cursor::new(noisy.into_bytes()), 64);
    let tailed = finish_stderr(collector, 64, Duration::from_secs(2));
    assert_eq!(tailed.len(), 64);
    assert!(String::from_utf8_lossy(&tailed).ends_with("TAIL_ERROR_LINE\n"));

    let fake_status = Command::new("git")
        .arg("--definitely-invalid-flag-xyz")
        .output()
        .unwrap()
        .status;
    let progress_flood = format!(
        "{}batch request: permission denied\n",
        "Downloading big_asset.bin (100 MB)\n".repeat(12)
    );
    let flood_collector =
        spawn_stderr_collector(io::Cursor::new(progress_flood.into_bytes()), 48);
    let flood_tail = finish_stderr(flood_collector, 48, Duration::from_secs(2));
    assert_eq!(
        summarize_lfs_fetch_stderr(&flood_tail, fake_status),
        "batch request: permission denied"
    );
    // When the trim offset lands cleanly on a line boundary, keep that full leading line.
    let mut exact_boundary = b"prefix\nError: host unreachable\nErrors logged to log\n".to_vec();
    trim_tail_to_cap(
        &mut exact_boundary,
        "Error: host unreachable\nErrors logged to log\n".len(),
    );
    assert_eq!(
        exact_boundary,
        b"Error: host unreachable\nErrors logged to log\n"
    );

    // Custom SSH command and non-OpenSSH ssh.variant detection respects later overrides.
    assert!(!has_custom_ssh_in_config_z(b""));
    assert!(!has_custom_ssh_in_config_z(b"ssh.variant\nauto\0"));
    assert!(!has_custom_ssh_in_config_z(b"ssh.variant\nSSH\0"));
    assert!(has_custom_ssh_in_config_z(b"ssh.variant\nplink\0"));
    assert!(has_custom_ssh_in_config_z(
        b"core.sshcommand\nssh -i ~/.ssh/work\0"
    ));
    assert!(!has_custom_ssh_in_config_z(
        b"core.sshcommand\nssh -i ~/.ssh/work\0core.sshcommand\n\0"
    ));
    assert!(!has_custom_ssh_in_config_z(
        b"ssh.variant\nplink\0ssh.variant\nssh\0"
    ));
    let ssh_cfg_repo = init_temp_repo();
    run_git(ssh_cfg_repo.path(), &["config", "ssh.variant", "plink"]);
    assert!(has_custom_ssh_command(ssh_cfg_repo.path()));
    run_git(ssh_cfg_repo.path(), &["config", "--unset", "ssh.variant"]);
    run_git(
        ssh_cfg_repo.path(),
        &["config", "core.sshCommand", "ssh -i /nonexistent"],
    );
    assert!(has_custom_ssh_command(ssh_cfg_repo.path()));

    // `finish_stderr` returns captured stderr promptly even if a lingering daemon
    // (such as `ssh ControlPersist`) holds the write end of stderr open past EOF.
    struct StallingPipeReader {
        first: Option<Vec<u8>>,
        hold_rx: Receiver<()>,
    }
    impl Read for StallingPipeReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if let Some(chunk) = self.first.take() {
                let n = chunk.len().min(buf.len());
                buf[..n].copy_from_slice(&chunk[..n]);
                return Ok(n);
            }
            let _ = self.hold_rx.recv();
            Ok(0)
        }
    }
    let (hold_tx, hold_rx) = mpsc::channel();
    let stalling_collector = spawn_stderr_collector(
        StallingPipeReader {
            first: Some(b"ssh: connect failed\n".to_vec()),
            hold_rx,
        },
        64,
    );
    let t_drain = Instant::now();
    let partial = finish_stderr(stalling_collector, 64, Duration::from_millis(80));
    assert!(
        t_drain.elapsed() < Duration::from_secs(2),
        "finish_stderr must not block on a lingering stderr writer"
    );
    assert_eq!(partial, b"ssh: connect failed\n");
    drop(hold_tx);

    // Stderr summarizer skips Downloading progress, log trailers, trailing '\r', and
    // strips the redundant `<unknown file>` smudge wrapper.
    let sample_stderr = b"Downloading <unknown file> (10 B)\r\n\
        progress 50%\rError downloading object: <unknown file> (fffffff): Smudge error: Error downloading <unknown file> (ffffffff): batch request: ssh: connect to host example.com: Connection timed out\r\n\
        Errors logged to '/tmp/lfs.log'.\n\
        Use `git lfs logs last` to view the log.\n";
    assert_eq!(
        summarize_lfs_fetch_stderr(sample_stderr, fake_status),
        "batch request: ssh: connect to host example.com: Connection timed out"
    );
    let trailing_cr_only = b"Error downloading object: auth failed\r";
    assert_eq!(
        summarize_lfs_fetch_stderr(trailing_cr_only, fake_status),
        "Error downloading object: auth failed"
    );

    // End-to-end local-remote fetch + in-flight cancellation tests when `git-lfs` is installed.
    let has_git_lfs = Command::new("git")
        .args(["lfs", "version"])
        .output()
        .is_ok_and(|o| o.status.success());
    if !has_git_lfs {
        return;
    }

    let work = tempfile::tempdir().unwrap();
    let remote = work.path().join("remote");
    let clone = work.path().join("clone");
    fs::create_dir_all(&remote).unwrap();
    run_git(&remote, &["init", "-q"]);
    run_git(&remote, &["config", "user.name", "Test"]);
    run_git(&remote, &["config", "user.email", "test@example.com"]);
    run_git(&remote, &["lfs", "install", "--local"]);
    run_git(&remote, &["lfs", "track", "*.dat"]);
    let actual = "fetched from local remote!\n";
    fs::write(remote.join("payload.dat"), actual).unwrap();
    run_git(&remote, &["add", ".gitattributes", "payload.dat"]);
    run_git(&remote, &["commit", "-q", "-m", "add lfs payload"]);

    let ptr_bytes = read_git_blob(&remote, OsStr::new("HEAD:payload.dat"))
        .unwrap()
        .expect("HEAD:payload.dat should exist");
    let pointer = parse_lfs_pointer(&ptr_bytes).expect("HEAD:payload.dat should be LFS pointer");

    let clone_status = Command::new("git")
        .env("LC_ALL", "C")
        .env("GIT_LFS_SKIP_SMUDGE", "1")
        .args(["clone", "-q"])
        .arg(&remote)
        .arg(&clone)
        .status()
        .unwrap();
    assert!(clone_status.success());
    // Even with lfs.fetchexclude configured, explicit single-object fetch must still succeed.
    run_git(&clone, &["config", "lfs.fetchexclude", "*"]);
    assert_eq!(find_local_lfs_object(&clone, &pointer).unwrap(), None);

    let fetched_path = fetch_local_lfs_object(&clone, &pointer, &active)
        .expect("explicit fetch should populate local LFS cache");
    assert_eq!(fs::read_to_string(&fetched_path).unwrap(), actual);
    assert_eq!(
        find_local_lfs_object(&clone, &pointer).unwrap().as_deref(),
        Some(fetched_path.as_path())
    );

    // Missing object on remote surfaces a clean Failed error.
    let absent_ptr = LfsPointer {
        oid: "f".repeat(64),
        size: 10,
    };
    assert!(matches!(
        fetch_local_lfs_object(&clone, &absent_ptr, &active),
        Err(LfsFetchError::Failed(_))
    ));

    // Real in-flight cancellation against a stalling local TCP listener terminates both
    // `git` and its `git-lfs` grandchild promptly without blocking on stderr EOF.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    let stall_repo = init_temp_repo();
    run_git(stall_repo.path(), &["config", "http.version", "HTTP/1.1"]);
    run_git(stall_repo.path(), &["config", "http.proxy", ""]);
    run_git(
        stall_repo.path(),
        &["config", "lfs.url", &format!("http://{addr}/lfs")],
    );
    let in_flight_cancel = std::sync::Arc::new(LfsCancelToken::new());
    let worker_cancel = std::sync::Arc::clone(&in_flight_cancel);
    let stall_root = stall_repo.path().to_path_buf();
    let (done_tx, done_rx) = mpsc::channel();
    let worker_ptr = absent_ptr.clone();
    let worker = thread::spawn(move || {
        let res = fetch_local_lfs_object(&stall_root, &worker_ptr, &worker_cancel);
        let _ = done_tx.send(res);
    });
    // Wait until `git-lfs` connects to the stalling listener so we know the child tree is live.
    let accept_deadline = Instant::now() + Duration::from_secs(5);
    let mut conn = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                if let Ok(early) = done_rx.try_recv() {
                    panic!("fetch_local_lfs_object exited before connecting: {early:?}");
                }
                assert!(
                    Instant::now() < accept_deadline,
                    "timed out waiting for git lfs smudge to connect to local listener"
                );
                thread::sleep(Duration::from_millis(10));
            }
            Err(err) => panic!("listener accept failed: {err}"),
        }
    };
    conn.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let started_cancel = Instant::now();
    in_flight_cancel.cancel();
    let res = done_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("cancelling in-flight git lfs smudge must return promptly");
    assert_eq!(res, Err(LfsFetchError::Cancelled));
    // Drain any buffered HTTP request bytes until EOF: proving the `git-lfs` grandchild
    // itself closed the socket (was killed with the process group rather than orphaned).
    let mut drain = [0u8; 1024];
    loop {
        match conn.read(&mut drain) {
            Ok(0) => break,
            Ok(_) => {}
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted
                ) =>
            {
                break;
            }
            Err(err) => panic!("git-lfs peer socket stayed open after cancel: {err}"),
        }
    }
    assert!(
        started_cancel.elapsed() < Duration::from_secs(3),
        "cancellation took too long: {:?}",
        started_cancel.elapsed()
    );
    worker.join().unwrap();

    // SSH helper attempting to open `/dev/tty` fails immediately (no SIGTTIN freeze)
    // because `fetch_local_lfs_object` spawns `git` in a detached session via `setsid()`.
    #[cfg(unix)]
    {
        let tty_repo = init_temp_repo();
        run_git(
            tty_repo.path(),
            &["remote", "add", "origin", "ssh://git@127.0.0.1:1/repo.git"],
        );
        run_git(
            tty_repo.path(),
            &["config", "core.sshCommand", "sh -c 'exec 3</dev/tty && read line <&3'"],
        );
        let t0 = Instant::now();
        let err = fetch_local_lfs_object(tty_repo.path(), &absent_ptr, &active)
            .expect_err("detached SSH attempt to read /dev/tty must fail promptly");
        assert!(matches!(err, LfsFetchError::Failed(_)));
        assert!(
            t0.elapsed() < Duration::from_secs(5),
            "SSH /dev/tty failure took too long: {:?}",
            t0.elapsed()
        );
    }
}

#[test]
fn find_repo_root_fast_and_deferred_git_diff_scan_work() {
    let repo = init_temp_repo();
    let nested = repo.path().join("a/b");
    std::fs::create_dir_all(&nested).unwrap();
    let file = nested.join("hello.txt");
    std::fs::write(&file, "v1\n").unwrap();
    run_git(repo.path(), &["add", "a/b/hello.txt"]);
    run_git(repo.path(), &["commit", "-q", "-m", "c1"]);
    std::fs::write(&file, "v2\n").unwrap();
    run_git(repo.path(), &["add", "a/b/hello.txt"]);
    run_git(repo.path(), &["commit", "-q", "-m", "c2"]);

    let expected = repo.path().canonicalize().unwrap();
    assert_eq!(find_repo_root_fast(repo.path()), Some(expected.clone()));
    assert_eq!(find_repo_root_fast(&nested), Some(expected.clone()));
    assert_eq!(find_repo_root_fast(&file), Some(expected.clone()));
    // Inside `.git` itself must return None so callers fall back to `git rev-parse`.
    assert_eq!(find_repo_root_fast(&repo.path().join(".git")), None);

    let non_repo = tempfile::tempdir().unwrap();
    assert_eq!(find_repo_root_fast(non_repo.path()), None);

    // Deferred `--git-diff` resolves revisions and scans on the background thread.
    let spec = GitDiffCliSpec::new(
        nested,
        vec![OsString::from("HEAD^..HEAD")],
        false,
        false,
        false,
    )
    .unwrap();
    let handle = spawn_deferred_git_diff_scan(crate::RepaintNotifier::new(), spec);
    let result = handle.rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let resolved = result.resolved_request.expect("resolved request");
    assert_eq!(resolved.left.label(), "HEAD^");
    assert_eq!(resolved.right.label(), "HEAD");
    let entries = result.entries.unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].rel_path, PathBuf::from("a/b/hello.txt"));
    assert!(!result.tree.is_empty());

    // Local flag conflicts fail synchronously in `GitDiffCliSpec::new` so the CLI
    // exits with status 2 before opening a window.
    assert!(GitDiffCliSpec::new(
        repo.path().to_path_buf(),
        vec![OsString::from("--cached"), OsString::from("HEAD^..HEAD")],
        false,
        false,
        false,
    )
    .is_err());

    // Deferred resolution errors (e.g. triple-dot range with no common ancestor)
    // still report their error through the scan result.
    run_git(repo.path(), &["branch", "-M", "main"]);
    run_git(repo.path(), &["checkout", "-q", "--orphan", "unrelated"]);
    std::fs::write(repo.path().join("orphan.txt"), "x\n").unwrap();
    run_git(repo.path(), &["add", "orphan.txt"]);
    run_git(repo.path(), &["commit", "-q", "-m", "orphan"]);
    run_git(repo.path(), &["checkout", "-q", "main"]);

    let bad_spec = GitDiffCliSpec::new(
        repo.path().to_path_buf(),
        vec![OsString::from("unrelated...HEAD")],
        false,
        false,
        false,
    )
    .unwrap();
    let bad_handle = spawn_deferred_git_diff_scan(crate::RepaintNotifier::new(), bad_spec);
    let bad_result = bad_handle.rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(bad_result.resolved_request.is_none());
    assert!(bad_result.entries.is_err());
}

#[test]
fn read_git_blob_probed_detects_binary_early_and_preserves_text_and_missing() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    run_git(root, &["init", "-q"]);
    std::fs::write(root.join("text.txt"), "hello world\n").unwrap();
    let mut bin = vec![0x89, b'P', b'N', b'G', 0x00, 0x01];
    bin.resize(256 * 1024, 0xAA);
    std::fs::write(root.join("blob.bin"), &bin).unwrap();
    run_git(root, &["add", "text.txt", "blob.bin"]);
    run_git(root, &["commit", "-q", "-m", "init"]);

    let cancel = LfsCancelToken::new();
    assert!(matches!(
        read_git_blob_probed(root, OsStr::new("HEAD:blob.bin"), &cancel).unwrap(),
        GitBlobLoad::Binary
    ));
    match read_git_blob_probed(root, OsStr::new("HEAD:text.txt"), &cancel).unwrap() {
        GitBlobLoad::Bytes(bytes) => assert_eq!(bytes, b"hello world\n"),
        _ => panic!("expected text bytes"),
    }
    assert!(matches!(
        read_git_blob_probed(root, OsStr::new("HEAD:missing.txt"), &cancel).unwrap(),
        GitBlobLoad::Missing
    ));
}

#[test]
fn strip_windows_verbatim_str_normalizes_safe_paths_only() {
    assert_eq!(
        strip_windows_verbatim_str(r"\\?\C:\work\repo").as_deref(),
        Some(r"C:\work\repo")
    );
    assert_eq!(
        strip_windows_verbatim_str(r"\\?\UNC\server\share\repo").as_deref(),
        Some(r"\\server\share\repo")
    );
    // Non-verbatim, volume GUID, reserved device names, trailing dots/spaces,
    // and paths >= MAX_PATH must remain untouched.
    assert_eq!(strip_windows_verbatim_str(r"C:\work\repo"), None);
    assert_eq!(
        strip_windows_verbatim_str(r"\\?\Volume{1234}\repo"),
        None
    );
    assert_eq!(strip_windows_verbatim_str(r"\\?\C:\work\CON\repo"), None);
    assert_eq!(
        strip_windows_verbatim_str(r"\\?\C:\work\CON .txt"),
        None
    );
    assert_eq!(
        strip_windows_verbatim_str(r"\\?\C:\work\nul.txt"),
        None
    );
    assert_eq!(strip_windows_verbatim_str(r"\\?\C:\work\trail.\repo"), None);
    assert_eq!(strip_windows_verbatim_str(r"\\?\C:\work\trail \repo"), None);
    let long_path = format!(r"\\?\C:\{}", "a".repeat(260));
    assert_eq!(strip_windows_verbatim_str(&long_path), None);
}

#[test]
fn parse_diff_numstat_z_handles_normal_binary_renames_tabs_and_unmerged_duplicates() {
    let raw = concat!(
        "10\t20\tsrc/main.rs\x00",
        "-\t-\timg.png\x00",
        "3\t1\t\x00old.rs\x00new.rs\x00",
        "2\t0\ta\tb.txt\x00",
        "0\t0\tconf.rs\x00",
        "7\t2\tconf.rs\x00",
        "5\t4\tconf2.rs\x00",
        "0\t0\tconf2.rs\x00",
    )
    .as_bytes();
    let parsed = parse_diff_numstat_z(raw);
    assert_eq!(
        parsed.get(Path::new("src/main.rs")),
        Some(&FileLineDelta::Lines {
            added: 10,
            removed: 20,
        })
    );
    assert_eq!(
        parsed.get(Path::new("img.png")),
        Some(&FileLineDelta::Binary)
    );
    assert_eq!(
        parsed.get(Path::new("new.rs")),
        Some(&FileLineDelta::Lines {
            added: 3,
            removed: 1,
        })
    );
    assert_eq!(
        parsed.get(Path::new("a\tb.txt")),
        Some(&FileLineDelta::Lines {
            added: 2,
            removed: 0,
        })
    );
    assert_eq!(
        parsed.get(Path::new("conf.rs")),
        Some(&FileLineDelta::Lines {
            added: 7,
            removed: 2,
        })
    );
    assert_eq!(
        parsed.get(Path::new("conf2.rs")),
        Some(&FileLineDelta::Lines {
            added: 5,
            removed: 4,
        })
    );
}

fn collect_git_deltas(
    req: GitDiffRequest,
    entries: Vec<GitEntry>,
) -> HashMap<(PathBuf, bool), FileLineDelta> {
    let ctx = egui::Context::default();
    let handle = spawn_git_line_deltas(ctx, req, entries);
    let mut map = HashMap::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    for (rx, is_untracked) in [(&handle.tracked_rx, false), (&handle.untracked_rx, true)] {
        loop {
            assert!(Instant::now() < deadline, "timed out waiting for git line deltas");
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(LineDeltaMsg::Batch(items)) => {
                    for (k, v) in items {
                        map.insert((k, is_untracked), v);
                    }
                }
                Ok(LineDeltaMsg::Finished) => break,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
    }
    map
}

#[test]
fn spawn_git_line_deltas_computes_status_diff_untracked_binary_and_unborn() {
    let dir = init_temp_repo();
    // 1. Unborn HEAD with staged text file and untracked file.
    fs::write(dir.path().join("unborn.txt"), "u1\nu2\n").unwrap();
    run_git(dir.path(), &["add", "unborn.txt"]);
    fs::write(dir.path().join("untracked.txt"), "x\ny\nz\n").unwrap();
    let unborn_req = GitDiffRequest::status(dir.path().to_path_buf());
    let unborn_entries = run_git_scan(&unborn_req).unwrap();
    let unborn_deltas = collect_git_deltas(unborn_req, unborn_entries);
    assert_eq!(
        unborn_deltas.get(&(PathBuf::from("unborn.txt"), false)),
        Some(&FileLineDelta::Lines {
            added: 2,
            removed: 0,
        })
    );
    assert_eq!(
        unborn_deltas.get(&(PathBuf::from("untracked.txt"), true)),
        Some(&FileLineDelta::Lines {
            added: 3,
            removed: 0,
        })
    );

    // 2. Normal repo with modified, deleted, renamed+edited, binary, and untracked files.
    fs::write(dir.path().join("mod.txt"), "a\nb\nc\n").unwrap();
    fs::write(dir.path().join("del.txt"), "d1\nd2\n").unwrap();
    fs::write(dir.path().join("ren.txt"), "r1\nr2\nr3\nr4\n").unwrap();
    fs::write(dir.path().join("bin.dat"), b"\x00\x01\x02").unwrap();
    fs::remove_file(dir.path().join("untracked.txt")).unwrap();
    run_git(dir.path(), &["add", "."]);
    run_git(dir.path(), &["commit", "-qm", "init"]);

    fs::write(dir.path().join("mod.txt"), "a\nb_new\nc\nd\n").unwrap();
    fs::remove_file(dir.path().join("del.txt")).unwrap();
    fs::remove_file(dir.path().join("ren.txt")).unwrap();
    fs::write(dir.path().join("ren_moved.txt"), "r1\nr2\nr3\nr4\nr5\n").unwrap();
    run_git(dir.path(), &["add", "ren.txt", "ren_moved.txt"]);
    fs::write(dir.path().join("bin.dat"), b"\x00\x09\x08").unwrap();
    fs::write(dir.path().join("new_text.txt"), "n1\nn2").unwrap();
    fs::write(dir.path().join("new_bin.dat"), b"HDR\x00\xff").unwrap();

    let status_req = GitDiffRequest::status(dir.path().to_path_buf());
    let status_entries = run_git_scan(&status_req).unwrap();
    let status_deltas = collect_git_deltas(status_req, status_entries);
    assert_eq!(
        status_deltas.get(&(PathBuf::from("mod.txt"), false)),
        Some(&FileLineDelta::Lines {
            added: 2,
            removed: 1,
        })
    );
    assert_eq!(
        status_deltas.get(&(PathBuf::from("del.txt"), false)),
        Some(&FileLineDelta::Lines {
            added: 0,
            removed: 2,
        })
    );
    assert_eq!(
        status_deltas.get(&(PathBuf::from("ren_moved.txt"), false)),
        Some(&FileLineDelta::Lines {
            added: 1,
            removed: 0,
        })
    );
    assert_eq!(
        status_deltas.get(&(PathBuf::from("bin.dat"), false)),
        Some(&FileLineDelta::Binary)
    );
    assert_eq!(
        status_deltas.get(&(PathBuf::from("new_text.txt"), true)),
        Some(&FileLineDelta::Lines {
            added: 2,
            removed: 0,
        })
    );
    assert_eq!(
        status_deltas.get(&(PathBuf::from("new_bin.dat"), true)),
        Some(&FileLineDelta::Binary)
    );

    // 3. Diff mode (`HEAD` + `--include-untracked`).
    let diff_req = GitDiffRequest::from_diff_cli(
        dir.path().to_path_buf(),
        vec![OsString::from("HEAD")],
        true,
        false,
        false,
    )
    .unwrap();
    let diff_entries = run_git_scan(&diff_req).unwrap();
    let diff_deltas = collect_git_deltas(diff_req, diff_entries);
    assert_eq!(
        diff_deltas.get(&(PathBuf::from("mod.txt"), false)),
        Some(&FileLineDelta::Lines {
            added: 2,
            removed: 1,
        })
    );
    assert_eq!(
        diff_deltas.get(&(PathBuf::from("new_text.txt"), true)),
        Some(&FileLineDelta::Lines {
            added: 2,
            removed: 0,
        })
    );
    assert_eq!(
        diff_deltas.get(&(PathBuf::from("new_bin.dat"), true)),
        Some(&FileLineDelta::Binary)
    );

    // 4. Diff mode with `--cached`, `--no-renames`, and pathspec scoping.
    let cached_req = GitDiffRequest::from_diff_cli(
        dir.path().to_path_buf(),
        vec![OsString::from("--cached"), OsString::from("--no-renames")],
        false,
        false,
        false,
    )
    .unwrap();
    let cached_entries = run_git_scan(&cached_req).unwrap();
    let cached_deltas = collect_git_deltas(cached_req, cached_entries);
    assert_eq!(
        cached_deltas.get(&(PathBuf::from("ren.txt"), false)),
        Some(&FileLineDelta::Lines {
            added: 0,
            removed: 4,
        })
    );
    assert_eq!(
        cached_deltas.get(&(PathBuf::from("ren_moved.txt"), false)),
        Some(&FileLineDelta::Lines {
            added: 5,
            removed: 0,
        })
    );

    let scoped_req = GitDiffRequest::from_diff_cli(
        dir.path().to_path_buf(),
        vec![
            OsString::from("HEAD"),
            OsString::from("--"),
            OsString::from("mod.txt"),
        ],
        false,
        false,
        false,
    )
    .unwrap();
    let scoped_entries = run_git_scan(&scoped_req).unwrap();
    let scoped_deltas = collect_git_deltas(scoped_req, scoped_entries);
    assert_eq!(scoped_deltas.len(), 1);
    assert_eq!(
        scoped_deltas.get(&(PathBuf::from("mod.txt"), false)),
        Some(&FileLineDelta::Lines {
            added: 2,
            removed: 1,
        })
    );
}

#[test]
fn spawn_git_line_deltas_handles_rd_ad_mm_conflicts_and_all_submodules() {
    // 1. Status edge cases: RD (staged rename then delete), AD (staged add then delete),
    // MM (staged edit reverted in worktree), and UU merge conflict.
    let dir = init_temp_repo();
    fs::write(dir.path().join("orig_rd.txt"), "r1\nr2\nr3\n").unwrap();
    fs::write(dir.path().join("mm.txt"), "same\n").unwrap();
    fs::write(dir.path().join("conf.txt"), "base\n").unwrap();
    fs::write(
        dir.path().join("sim_old.txt"),
        "line1\nline2\nline3\nline4\nline5\n",
    )
    .unwrap();
    run_git(dir.path(), &["add", "."]);
    run_git(dir.path(), &["commit", "-qm", "base"]);

    run_git(dir.path(), &["checkout", "-qb", "side"]);
    fs::write(dir.path().join("conf.txt"), "side1\nside2\n").unwrap();
    run_git(dir.path(), &["commit", "-qam", "side"]);
    run_git(dir.path(), &["checkout", "-q", "-"]);
    fs::write(dir.path().join("conf.txt"), "main1\n").unwrap();
    run_git(dir.path(), &["commit", "-qam", "main"]);
    let merge_st = Command::new("git")
        .env("LC_ALL", "C")
        .arg("-C")
        .arg(dir.path())
        .args(["merge", "side"])
        .status()
        .unwrap();
    assert!(!merge_st.success(), "merge should produce a conflict");

    // RD: git mv orig_rd.txt moved_rd.txt, then delete moved_rd.txt from worktree.
    run_git(dir.path(), &["mv", "orig_rd.txt", "moved_rd.txt"]);
    fs::remove_file(dir.path().join("moved_rd.txt")).unwrap();
    // AD: staged new file then deleted from worktree.
    fs::write(dir.path().join("ad.txt"), "temp\n").unwrap();
    run_git(dir.path(), &["add", "ad.txt"]);
    fs::remove_file(dir.path().join("ad.txt")).unwrap();
    // MM canceling out: stage a change, then restore HEAD content in worktree.
    fs::write(dir.path().join("mm.txt"), "edited\n").unwrap();
    run_git(dir.path(), &["add", "mm.txt"]);
    fs::write(dir.path().join("mm.txt"), "same\n").unwrap();
    // Unstaged delete + separate staged add with identical content: git diff HEAD pairs
    // them under `sim_new.txt`, leaving `sim_old.txt` absent from numstat.
    fs::remove_file(dir.path().join("sim_old.txt")).unwrap();
    fs::write(
        dir.path().join("sim_new.txt"),
        "line1\nline2\nline3\nline4\nline5\nline6\n",
    )
    .unwrap();
    run_git(dir.path(), &["add", "sim_new.txt"]);

    let status_req = GitDiffRequest::status(dir.path().to_path_buf());
    let status_entries = run_git_scan(&status_req).unwrap();
    let status_deltas = collect_git_deltas(status_req, status_entries);
    assert_eq!(
        status_deltas.get(&(PathBuf::from("moved_rd.txt"), false)),
        Some(&FileLineDelta::Lines {
            added: 0,
            removed: 3,
        }),
        "RD entry should inherit deletion line count from its orig_path"
    );
    assert_eq!(
        status_deltas.get(&(PathBuf::from("ad.txt"), false)),
        Some(&FileLineDelta::Lines {
            added: 0,
            removed: 0,
        })
    );
    assert_eq!(
        status_deltas.get(&(PathBuf::from("mm.txt"), false)),
        Some(&FileLineDelta::Lines {
            added: 0,
            removed: 0,
        })
    );
    assert!(
        matches!(
            status_deltas.get(&(PathBuf::from("conf.txt"), false)),
            Some(FileLineDelta::Lines { added, .. }) if *added > 0
        ),
        "conflicted UU file should report its delta against HEAD: {:?}",
        status_deltas.get(&(PathBuf::from("conf.txt"), false))
    );
    assert_eq!(
        status_deltas.get(&(PathBuf::from("sim_old.txt"), false)),
        Some(&FileLineDelta::Lines {
            added: 0,
            removed: 5,
        }),
        "deleted file with a separate staged add should report its full deleted line count"
    );

    // 2. AllSubmodules mode: superproject + nested submodule tracked and untracked deltas.
    let sub_origin = init_temp_repo();
    fs::write(sub_origin.path().join("lib.rs"), "fn a() {}\nfn b() {}\n").unwrap();
    run_git(sub_origin.path(), &["add", "."]);
    run_git(sub_origin.path(), &["commit", "-qm", "sub init"]);

    let super_dir = init_temp_repo();
    fs::write(super_dir.path().join("root.txt"), "r1\n").unwrap();
    run_git(super_dir.path(), &["add", "."]);
    run_git(super_dir.path(), &["commit", "-qm", "super init"]);
    run_git(
        super_dir.path(),
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            sub_origin.path().to_str().unwrap(),
            "deps/submod",
        ],
    );
    run_git(super_dir.path(), &["commit", "-qam", "add submodule"]);

    fs::write(super_dir.path().join("root.txt"), "r1\nr2\n").unwrap();
    fs::write(
        super_dir.path().join("deps/submod/lib.rs"),
        "fn a() {}\nfn b2() {}\nfn c() {}\n",
    )
    .unwrap();
    fs::write(super_dir.path().join("deps/submod/extra.rs"), "e1\ne2\n").unwrap();

    let all_sub_req = GitDiffRequest::from_diff_cli(
        super_dir.path().to_path_buf(),
        Vec::new(),
        false,
        true,
        false,
    )
    .unwrap();
    let all_sub_entries = run_git_scan(&all_sub_req).unwrap();
    let all_sub_deltas = collect_git_deltas(all_sub_req, all_sub_entries);
    assert_eq!(
        all_sub_deltas.get(&(PathBuf::from("root.txt"), false)),
        Some(&FileLineDelta::Lines {
            added: 1,
            removed: 0,
        })
    );
    assert_eq!(
        all_sub_deltas.get(&(Path::new("deps").join("submod").join("lib.rs"), false)),
        Some(&FileLineDelta::Lines {
            added: 2,
            removed: 1,
        })
    );
    assert_eq!(
        all_sub_deltas.get(&(Path::new("deps").join("submod").join("extra.rs"), true)),
        Some(&FileLineDelta::Lines {
            added: 2,
            removed: 0,
        })
    );
}

#[test]
fn revert_skips_same_file_dest_and_preserves_dest_and_count_on_rm_or_unlink_failure() {
    let dir = init_temp_repo();
    let root = dir.path();
    fs::create_dir_all(root.join("sub")).unwrap();
    fs::write(root.join("a.txt"), "orig\n").unwrap();
    fs::write(root.join("b.txt"), "other\n").unwrap();
    run_git(root, &["add", "."]);
    run_git(root, &["commit", "-qm", "init"]);

    assert!(same_file_on_disk(
        &root.join("a.txt"),
        &root.join("sub/../a.txt")
    ));
    assert!(!same_file_on_disk(&root.join("a.txt"), &root.join("b.txt")));
    assert!(!same_file_on_disk(
        &root.join("a.txt"),
        &root.join("missing.txt")
    ));
    #[cfg(unix)]
    {
        fs::hard_link(root.join("a.txt"), root.join("a_hard.txt")).unwrap();
        std::os::unix::fs::symlink(root.join("a.txt"), root.join("a_sym.txt")).unwrap();
        assert!(same_file_on_disk(
            &root.join("a.txt"),
            &root.join("a_hard.txt")
        ));
        assert!(!same_file_on_disk(
            &root.join("a.txt"),
            &root.join("a_sym.txt")
        ));
    }

    // Rename whose destination aliases the restored source on disk must not delete the source.
    fs::write(root.join("a.txt"), "edited\n").unwrap();
    let alias_entry = GitEntry {
        repo_root: root.to_path_buf(),
        tree_path: PathBuf::from("sub/../a.txt"),
        rel_path: PathBuf::from("sub/../a.txt"),
        orig_path: Some(PathBuf::from("a.txt")),
        status_code: "R ".into(),
        similarity: None,
        kind: GitStatusKind::Renamed,
        left_present: true,
        right_present: true,
        right_is_symlink: false,
    };
    assert_eq!(revert_entries(&GitSide::Index, &[&alias_entry]).unwrap(), 1);
    assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), "orig\n");

    // Failed `git rm --cached` (staged rename with an extra unstaged edit on dest) must
    // neither unlink `dest` nor count the failed rename in `total`.
    let head = GitSide::Tree {
        rev: "HEAD".into(),
        label: "HEAD".into(),
    };
    let solo = init_temp_repo();
    fs::write(solo.path().join("old.txt"), "l1\nl2\nl3\n").unwrap();
    run_git(solo.path(), &["add", "."]);
    run_git(solo.path(), &["commit", "-qm", "init"]);
    run_git(solo.path(), &["mv", "old.txt", "new.txt"]);
    fs::write(solo.path().join("new.txt"), "l1\nl2\nl3\nunstaged\n").unwrap();
    let solo_entries = run_git_status(solo.path()).unwrap();
    let solo_rename = solo_entries
        .iter()
        .find(|e| e.rel_path == Path::new("new.txt"))
        .unwrap();
    let solo_err = revert_entries(&head, &[solo_rename]).unwrap_err();
    assert!(solo_err.contains("git rm --cached failed"), "{solo_err}");
    assert!(!solo_err.contains("Reverted"), "{solo_err}");
    assert_eq!(
        fs::read_to_string(solo.path().join("new.txt")).unwrap(),
        "l1\nl2\nl3\nunstaged\n"
    );

    // Mixed batch counts only the file whose revert fully succeeded.
    let mixed = init_temp_repo();
    fs::write(mixed.path().join("edit.txt"), "v1\n").unwrap();
    fs::write(mixed.path().join("old.txt"), "l1\nl2\nl3\n").unwrap();
    run_git(mixed.path(), &["add", "."]);
    run_git(mixed.path(), &["commit", "-qm", "init"]);
    fs::write(mixed.path().join("edit.txt"), "v2\n").unwrap();
    run_git(mixed.path(), &["mv", "old.txt", "new.txt"]);
    fs::write(mixed.path().join("new.txt"), "l1\nl2\nl3\nunstaged\n").unwrap();
    let mixed_entries = run_git_status(mixed.path()).unwrap();
    let refs: Vec<&GitEntry> = mixed_entries.iter().collect();
    let mixed_err = revert_entries(&head, &refs).unwrap_err();
    assert!(
        mixed_err.starts_with("Reverted 1 file(s); errors:"),
        "{mixed_err}"
    );
    assert_eq!(fs::read_to_string(mixed.path().join("edit.txt")).unwrap(), "v1\n");
    assert!(mixed.path().join("new.txt").exists());

    // Unlink failure (destination replaced by a directory) does not count toward `total`.
    let dir_dest = init_temp_repo();
    fs::write(dir_dest.path().join("keep.txt"), "k\n").unwrap();
    run_git(dir_dest.path(), &["add", "."]);
    run_git(dir_dest.path(), &["commit", "-qm", "init"]);
    fs::create_dir_all(dir_dest.path().join("dest_dir")).unwrap();
    let dir_entry = GitEntry {
        repo_root: dir_dest.path().to_path_buf(),
        tree_path: PathBuf::from("dest_dir"),
        rel_path: PathBuf::from("dest_dir"),
        orig_path: Some(PathBuf::from("keep.txt")),
        status_code: "R ".into(),
        similarity: None,
        kind: GitStatusKind::Renamed,
        left_present: true,
        right_present: true,
        right_is_symlink: false,
    };
    let dir_err = revert_entries(&GitSide::Index, &[&dir_entry]).unwrap_err();
    assert!(
        dir_err.contains("Refusing to recursively delete directory"),
        "{dir_err}"
    );
    assert!(!dir_err.contains("Reverted"), "{dir_err}");
    assert!(dir_dest.path().join("dest_dir").is_dir());
}

#[test]
fn get_submodule_paths_validates_canonicalizes_and_deduplicates() {
    let parent = tempfile::tempdir().unwrap();
    let outside = parent.path().join("escape");
    fs::create_dir_all(outside.join(".git")).unwrap();

    let repo = parent.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    run_git(&repo, &["init", "-q"]);
    fs::create_dir_all(repo.join("valid/.git")).unwrap();

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&outside, repo.join("sym_escape")).unwrap();
        std::os::unix::fs::symlink(&repo, repo.join("sym_self")).unwrap();
    }

    let abs_outside = outside.to_string_lossy().replace('\\', "/");
    let gitmodules = format!(
        "[submodule \"good\"]\n\tpath = valid\n\turl = https://example.com/v\n\
         [submodule \"dup\"]\n\tpath = valid\n\turl = https://example.com/v\n\
         [submodule \"dup_slash\"]\n\tpath = valid/\n\turl = https://example.com/v\n\
         [submodule \"parent\"]\n\tpath = ../escape\n\turl = https://example.com/e\n\
         [submodule \"abs\"]\n\tpath = {abs_outside}\n\turl = https://example.com/a\n\
         [submodule \"dot\"]\n\tpath = .\n\turl = https://example.com/d\n\
         [submodule \"empty\"]\n\tpath =\n\turl = https://example.com/z\n\
         [submodule \"sym_escape\"]\n\tpath = sym_escape\n\turl = https://example.com/s\n\
         [submodule \"sym_self\"]\n\tpath = sym_self\n\turl = https://example.com/r\n"
    );
    fs::write(repo.join(".gitmodules"), gitmodules).unwrap();

    assert_eq!(get_submodule_paths(&repo), vec![PathBuf::from("valid")]);
}

#[test]
fn porcelain_v2_filters_gitlinks_and_keeps_duplicate_untracked_entry_and_deltas() {
    let dir = init_temp_repo();
    let root = dir.path();
    fs::write(root.join("sub"), "regular replacement\n").unwrap();
    let raw = concat!(
        "# branch.head main\0",
        "1 D. S... 160000 000000 000000 1111111 0000000 sub\0",
        "? sub\0",
        "1 .M N... 100644 100644 100644 1111111 1111111  lead.txt\0",
        "2 R. N... 100644 100644 100644 1111111 1111111 R100 new.txt\0old.txt\0",
        "2 R. S... 160000 160000 160000 1111111 1111111 R100 sub2\0sub1\0",
        "u UU S... 160000 160000 160000 160000 111 222 333 sub_conf\0",
        "u AU N... 000000 100644 000000 100644 000 222 000 ours.txt\0",
    )
    .as_bytes();
    let parsed = parse_porcelain_v2_z(root, raw);
    assert_eq!(parsed.len(), 4);
    assert_eq!(parsed[0].rel_path, Path::new("sub"));
    assert_eq!(parsed[0].kind, GitStatusKind::Untracked);
    assert_eq!(parsed[1].rel_path, Path::new(" lead.txt"));
    assert_eq!(parsed[1].status_code, " M");
    assert_eq!(parsed[2].rel_path, Path::new("new.txt"));
    assert_eq!(parsed[2].orig_path.as_deref(), Some(Path::new("old.txt")));
    assert_eq!(parsed[3].rel_path, Path::new("ours.txt"));
    assert!(parsed[3].left_present && parsed[3].right_present);

    // `D  foo.txt` + `?? foo.txt` at the same path keep distinct line deltas.
    fs::write(root.join("foo.txt"), "a\nb\nc\n").unwrap();
    run_git(root, &["add", "foo.txt"]);
    run_git(root, &["commit", "-qm", "init"]);
    run_git(root, &["rm", "--cached", "-q", "foo.txt"]);
    fs::write(root.join("foo.txt"), "x1\nx2\nx3\nx4\nx5\n").unwrap();

    let req = GitDiffRequest::status(root.to_path_buf());
    let entries = run_git_scan(&req).unwrap();
    assert!(entries
        .iter()
        .any(|e| e.rel_path == Path::new("foo.txt") && e.kind == GitStatusKind::Deleted));
    assert!(entries
        .iter()
        .any(|e| e.rel_path == Path::new("foo.txt") && e.kind == GitStatusKind::Untracked));
    let deltas = collect_git_deltas(req, entries);
    assert_eq!(
        deltas.get(&(PathBuf::from("foo.txt"), false)),
        Some(&FileLineDelta::Lines {
            added: 0,
            removed: 3,
        })
    );
    assert_eq!(
        deltas.get(&(PathBuf::from("foo.txt"), true)),
        Some(&FileLineDelta::Lines {
            added: 5,
            removed: 0,
        })
    );
}

#[test]
fn rejects_combined_diffs_extra_revisions_and_handles_non_utf8_short_flags() {
    let combined = b"::100644 100644 100644 111 222 333 MM\0a.txt\0";
    assert!(parse_diff_raw_z_checked(Path::new("/repo"), Path::new(""), combined)
        .unwrap_err()
        .contains("Combined diffs"));
    let extra_field = b":100644 100644 111 222 M extra\0a.txt\0";
    assert!(parse_diff_raw_z_checked(Path::new("/repo"), Path::new(""), extra_field)
        .unwrap_err()
        .contains("Combined diffs"));
    let short_header = b":100644 100644 111\0a.txt\0";
    assert!(parse_diff_raw_z_checked(Path::new("/repo"), Path::new(""), short_header).is_err());

    let dir = init_temp_repo();
    let root = dir.path();
    for (i, content) in ["1\n", "2\n", "3\n"].into_iter().enumerate() {
        fs::write(root.join("a.txt"), content).unwrap();
        run_git(root, &["add", "a.txt"]);
        run_git(root, &["commit", "-qm", &format!("c{i}")]);
    }

    for bad in [
        vec!["HEAD~2", "HEAD~1", "HEAD"],
        vec!["HEAD~2..HEAD~1", "HEAD"],
    ] {
        let os: Vec<OsString> = bad.iter().map(OsString::from).collect();
        let err = GitDiffRequest::from_diff_cli(root.to_path_buf(), os, false, false, false)
            .unwrap_err();
        assert!(err.contains("At most two revisions"), "{bad:?}: {err}");
        assert!(err.contains("--"), "{bad:?}: {err}");
    }

    // Real pathspecs before `--` and revisions placed after `--` remain accepted.
    for ok in [
        vec!["HEAD~2", "HEAD~1", "a.txt"],
        vec!["HEAD~2", "HEAD~1", "--", "HEAD"],
    ] {
        let os: Vec<OsString> = ok.iter().map(OsString::from).collect();
        assert!(
            GitDiffRequest::from_diff_cli(root.to_path_buf(), os, false, false, false).is_ok(),
            "expected {ok:?} to be accepted"
        );
    }

    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        let raw_flag = OsString::from_vec(vec![b'-', b'S', 0xff]);
        let parsed = parse_git_diff_args(root, &[raw_flag.clone(), OsString::from("HEAD")]);
        assert_eq!(parsed.revisions, vec!["HEAD".to_owned()]);
        assert!(GitDiffCliSpec::new(root.to_path_buf(), vec![raw_flag], false, true, false).is_ok());
    }
}

#[test]
fn all_submodules_scan_handles_unborn_head_and_file_named_head() {
    let unborn = init_temp_repo();
    fs::write(unborn.path().join("staged.txt"), "s\n").unwrap();
    run_git(unborn.path(), &["add", "staged.txt"]);
    fs::write(unborn.path().join("untracked.txt"), "u\n").unwrap();
    let unborn_req = GitDiffRequest::from_diff_cli(
        unborn.path().to_path_buf(),
        Vec::new(),
        false,
        true,
        false,
    )
    .unwrap();
    let unborn_entries = run_git_scan(&unborn_req).unwrap();
    assert!(unborn_entries
        .iter()
        .any(|e| e.rel_path == Path::new("staged.txt") && e.kind == GitStatusKind::Added));
    assert!(unborn_entries
        .iter()
        .any(|e| e.rel_path == Path::new("untracked.txt") && e.kind == GitStatusKind::Untracked));

    let named = init_temp_repo();
    fs::write(named.path().join("HEAD"), "v1\n").unwrap();
    run_git(named.path(), &["add", "HEAD"]);
    run_git(named.path(), &["commit", "-qm", "init"]);
    fs::write(named.path().join("HEAD"), "v2\n").unwrap();
    let named_req = GitDiffRequest::from_diff_cli(
        named.path().to_path_buf(),
        Vec::new(),
        false,
        true,
        false,
    )
    .unwrap();
    let named_entries = run_git_scan(&named_req).unwrap();
    assert_eq!(named_entries.len(), 1);
    assert_eq!(named_entries[0].rel_path, Path::new("HEAD"));
}

#[test]
fn read_git_blob_probed_enforces_size_limit_and_dashdash_and_env_override_list() {
    assert_eq!(GIT_PATH_OVERRIDE_ENVS, &["GIT_CEILING_DIRECTORIES"]);

    let dir = init_temp_repo();
    let root = dir.path();
    fs::write(root.join("exact.txt"), "0123456789").unwrap();
    fs::write(root.join("over.txt"), "01234567890").unwrap();
    let large_text = vec![b'a'; 12 * 1024];
    fs::write(root.join("large.txt"), &large_text).unwrap();
    let mut large_bin = vec![b'a'; 12 * 1024];
    large_bin[0] = 0;
    fs::write(root.join("large.bin"), &large_bin).unwrap();
    run_git(root, &["add", "."]);
    run_git(root, &["commit", "-qm", "init"]);

    let cancel = LfsCancelToken::new();
    match read_git_blob_probed_with_limit(root, OsStr::new("HEAD:exact.txt"), &cancel, 10).unwrap()
    {
        GitBlobLoad::Bytes(b) => assert_eq!(b, b"0123456789"),
        _ => panic!("expected exact-limit bytes"),
    }
    assert!(
        read_git_blob_probed_with_limit(root, OsStr::new("HEAD:over.txt"), &cancel, 10)
            .is_err()
    );
    assert!(
        read_git_blob_probed_with_limit(root, OsStr::new("HEAD:large.txt"), &cancel, 10 * 1024)
            .is_err()
    );
    // Exact cap must not over-allocate via amortized doubling past `max_bytes`.
    match read_git_blob_probed_with_limit(root, OsStr::new("HEAD:large.txt"), &cancel, 12 * 1024)
        .unwrap()
    {
        GitBlobLoad::Bytes(b) => {
            assert_eq!(b.len(), 12 * 1024);
            assert!(b.capacity() <= 12 * 1024, "cap={}", b.capacity());
        }
        _ => panic!("expected text bytes"),
    }
    match read_git_blob_text_probed(root, OsStr::new("HEAD:exact.txt"), true, &cancel).unwrap() {
        GitBlobTextLoad::Text(blob) => {
            assert_eq!(blob.outcome.buffer.rope().to_string(), "0123456789");
            assert!(blob.lfs_pointer.is_none());
        }
        _ => panic!("expected streamed text blob"),
    }
    assert!(matches!(
        read_git_blob_probed_with_limit(root, OsStr::new("HEAD:large.bin"), &cancel, 10 * 1024)
            .unwrap(),
        GitBlobLoad::Binary
    ));
    assert!(matches!(
        read_git_blob_text_probed(root, OsStr::new("HEAD:large.bin"), true, &cancel).unwrap(),
        GitBlobTextLoad::Binary
    ));
    assert!(matches!(
        read_git_blob_text_probed(root, OsStr::new("HEAD:does-not-exist.txt"), true, &cancel)
            .unwrap(),
        GitBlobTextLoad::Missing
    ));
    // Leading `--` separates `git cat-file` options from the object spec.
    assert!(read_git_blob_probed(root, OsStr::new("--help"), &cancel).is_err());
}

#[test]
fn revert_entries_rolls_back_unstaged_rename_when_restore_fails() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    run_git(root, &["init", "-q"]);
    run_git(root, &["config", "user.name", "Test"]);
    run_git(root, &["config", "user.email", "test@example.com"]);
    fs::write(root.join("old.txt"), "hello\n").unwrap();
    run_git(root, &["add", "--", "old.txt"]);
    run_git(root, &["commit", "-q", "-m", "init"]);

    run_git(root, &["mv", "--", "old.txt", "new.txt"]);
    let entries = run_git_status(root).unwrap();
    let rename_entry = entries
        .iter()
        .find(|e| e.rel_path == Path::new("new.txt"))
        .expect("staged rename entry should exist");
    // Use a nonexistent revision so `git restore --source=...` fails after
    // `git rm --cached -- new.txt` has already removed `new.txt` from the index.
    let missing_rev = GitSide::Tree {
        rev: "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef".into(),
        label: "missing".into(),
    };
    assert!(revert_entries(&missing_rev, &[rename_entry]).is_err());
    let staged = Command::new("git")
        .current_dir(root)
        .args(["ls-files", "--stage", "--", "new.txt"])
        .output()
        .unwrap();
    assert!(
        !staged.stdout.is_empty(),
        "new.txt must remain staged in the index after git restore rollback"
    );
    assert!(root.join("new.txt").exists());
}

#[test]
fn revert_entries_does_not_restage_dest_for_already_restored_source_in_failed_chunk() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    run_git(root, &["init", "-q"]);
    run_git(root, &["config", "user.name", "Test"]);
    run_git(root, &["config", "user.email", "test@example.com"]);
    fs::write(root.join("a_old.txt"), "hello\n").unwrap();
    fs::create_dir(root.join("z_dir")).unwrap();
    fs::write(root.join("z_dir/b.txt"), "world\n").unwrap();
    run_git(root, &["add", "--", "a_old.txt", "z_dir/b.txt"]);
    run_git(root, &["commit", "-q", "-m", "init"]);

    run_git(root, &["mv", "--", "a_old.txt", "a_new.txt"]);
    fs::write(root.join("a_new.txt"), "edited\n").unwrap();
    run_git(root, &["add", "--", "a_new.txt"]);
    // Remove `z_dir/b.txt`, read its `GitEntry`, then place a directory + read-only
    // parent so the single chunk restores `a_old.txt` and then fails on `z_dir/b.txt`.
    fs::remove_file(root.join("z_dir/b.txt")).unwrap();
    let entries = run_git_status(root).unwrap();
    let rename_entry = entries
        .iter()
        .find(|e| e.rel_path == Path::new("a_new.txt"))
        .expect("rename entry");
    let blocked_entry = entries
        .iter()
        .find(|e| e.rel_path == Path::new("z_dir/b.txt"))
        .expect("deleted entry");
    fs::create_dir(root.join("z_dir/b.txt")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(root.join("z_dir"), fs::Permissions::from_mode(0o555)).unwrap();
    }
    let head = GitSide::Tree {
        rev: "HEAD".into(),
        label: "HEAD".into(),
    };
    let res = revert_entries(&head, &[rename_entry, blocked_entry]);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(root.join("z_dir"), fs::Permissions::from_mode(0o755));
    }
    #[cfg(unix)]
    {
        assert!(res.is_err());
        let old_staged = Command::new("git")
            .current_dir(root)
            .args(["ls-files", "--stage", "--", "a_old.txt"])
            .output()
            .unwrap();
        let new_staged = Command::new("git")
            .current_dir(root)
            .args(["ls-files", "--stage", "--", "a_new.txt"])
            .output()
            .unwrap();
        if !old_staged.stdout.is_empty() {
            assert!(
                new_staged.stdout.is_empty(),
                "a_new.txt must not be re-staged alongside already-restored a_old.txt"
            );
        } else {
            assert!(
                !new_staged.stdout.is_empty(),
                "a_new.txt must be rolled back into the index when a_old.txt was not restored"
            );
        }
    }
    #[cfg(not(unix))]
    let _ = res;
}
