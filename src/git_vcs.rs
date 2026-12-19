use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui;

/// Well-known SHA-1 of Git's empty tree object (`git hash-object -t tree /dev/null`),
/// used as the left base when diffing a root commit with no parent.
pub const EMPTY_TREE_SHA: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

const AUTO_EXPAND_LIMIT: usize = 200;

const MASK_MODIFIED: u8 = 1 << 0;
const MASK_ADDED: u8 = 1 << 1;
const MASK_DELETED: u8 = 1 << 2;
const MASK_CONFLICTED: u8 = 1 << 3;

/// `git diff` options that consume a separate following argument token.
const OPTIONS_WITH_ARGS: &[&str] = &[
    "-S",
    "-G",
    "-O",
    "-I",
    "-l",
    "--ignore-matching-lines",
    "--diff-algorithm",
    "--inter-hunk-context",
    "--anchored",
    "--find-object",
    "--word-diff-regex",
    "--output",
    "--diff-filter",
    "--ws-error-highlight",
    "--src-prefix",
    "--dst-prefix",
    "--line-prefix",
    "--skip-to",
    "--rotate-to",
    "--max-depth",
];

/// Classifies a short `git diff` option that terminates a short-flag cluster by
/// consuming any remaining attached characters (`-Sfoo`, `-C50%`), returning
/// `Some(true)` when no characters follow in the cluster and the next CLI token is
/// consumed as its value, `Some(false)` when its argument is optional/attached, or
/// `None` for regular boolean short flags.
fn short_flag_cluster_tail_consumes_next(ch: char, remaining: &str) -> Option<bool> {
    if matches!(ch, 'S' | 'G' | 'O' | 'I' | 'l') {
        Some(remaining.is_empty())
    } else if matches!(ch, 'M' | 'C' | 'B') {
        Some(false)
    } else {
        None
    }
}

/// Scans a single-dash short option token (such as `-w`, `-C50%`, `-wSfoo`, or `-wS`),
/// rejecting unsupported format/side-changing flags and returning `Ok(true)` when the
/// trailing short option requires a separate following CLI token as its argument.
fn scan_short_flag_cluster(s: &str) -> Result<bool, String> {
    let mut chars = s[1..].chars();
    while let Some(ch) = chars.next() {
        if matches!(ch, 'p' | 'u' | 's' | 'U' | 'X') {
            let label = if s.len() == 2 {
                format!("'{s}'")
            } else {
                format!("'-{ch}' (in '{s}')")
            };
            return Err(format!(
                "git diff flag {label} changes diff output format and is not supported in contra."
            ));
        }
        if matches!(ch, 'R' | 'c' | 'm' | '0' | '1' | '2' | '3') {
            let label = if s.len() == 2 {
                format!("'{s}'")
            } else {
                format!("'-{ch}' (in '{s}')")
            };
            return Err(format!(
                "git diff flag {label} changes compared diff sides and is not supported in contra."
            ));
        }
        if let Some(consumes_next) = short_flag_cluster_tail_consumes_next(ch, chars.as_str()) {
            return Ok(consumes_next);
        }
    }
    Ok(false)
}

/// Returns `true` when `arg` is a `git diff` option that consumes the next CLI token
/// as its value (either a long option in `OPTIONS_WITH_ARGS` or a short option cluster
/// ending in an unattached `-S`, `-G`, `-O`, `-I`, or `-l`).
pub(crate) fn git_diff_arg_consumes_next(arg: &OsStr) -> bool {
    let lossy = arg.to_string_lossy();
    let s = lossy.as_ref();
    if !s.starts_with('-') || s == "-" || s == "--" {
        return false;
    }
    if s.starts_with("--") {
        return OPTIONS_WITH_ARGS.contains(&s);
    }
    let mut chars = s[1..].chars();
    while let Some(ch) = chars.next() {
        if let Some(consumes_next) = short_flag_cluster_tail_consumes_next(ch, chars.as_str()) {
            return consumes_next;
        }
    }
    false
}

/// Rejects `git diff` flags that alter `--raw -z` framing, redirect output,
/// strip repository-root prefixes, or change which sides are compared.
fn validate_git_diff_args(args: &[OsString]) -> Result<(), String> {
    let mut i = 0usize;
    while i < args.len() {
        let arg = &args[i];
        if arg == "--" {
            break;
        }
        let lossy = arg.to_string_lossy();
        let s = lossy.as_ref();
        if s.starts_with('-') && s != "-" {
            if s == "--relative" || s.starts_with("--relative=") {
                return Err(format!(
                    "git diff flag '{s}' is not supported in contra (pass a pathspec such as '.' or '-- <path>' to scope to a subdirectory)."
                ));
            }
            if matches!(
                s,
                "--name-only"
                    | "--name-status"
                    | "--numstat"
                    | "--shortstat"
                    | "--summary"
                    | "--compact-summary"
                    | "--check"
                    | "--patch"
                    | "--no-patch"
                    | "--patch-with-raw"
                    | "--patch-with-stat"
                    | "--stat"
                    | "--dirstat"
                    | "--dirstat-by-file"
                    | "--cumulative"
                    | "--unified"
                    | "--binary"
                    | "--word-diff"
                    | "--color-words"
                    | "--output"
                    | "--exit-code"
                    | "--quiet"
                    | "--ext-diff"
            ) || s.starts_with("--stat=")
                || s.starts_with("--stat-width=")
                || s.starts_with("--stat-name-width=")
                || s.starts_with("--stat-graph-width=")
                || s.starts_with("--stat-count=")
                || s.starts_with("--dirstat=")
                || s.starts_with("--dirstat-by-file=")
                || s.starts_with("--unified=")
                || s.starts_with("--word-diff=")
                || s.starts_with("--color-words=")
                || s.starts_with("--output=")
                || s.starts_with("--output-indicator-")
            {
                return Err(format!(
                    "git diff flag '{s}' changes diff output format and is not supported in contra."
                ));
            }
            if matches!(
                s,
                "--merge-base"
                    | "--no-index"
                    | "--cc"
                    | "--combined-all-paths"
                    | "--base"
                    | "--ours"
                    | "--theirs"
                    | "--diff-merges"
            ) || s.starts_with("--diff-merges=")
            {
                return Err(format!(
                    "git diff flag '{s}' changes compared diff sides and is not supported in contra."
                ));
            }
            if !s.starts_with("--") {
                let takes_next = scan_short_flag_cluster(s)?;
                i += if takes_next { 2 } else { 1 };
                continue;
            }
            if OPTIONS_WITH_ARGS.contains(&s) {
                i += 2;
                continue;
            }
        }
        i += 1;
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GitSide {
    Tree { rev: String, label: String },
    Index,
    Worktree,
}

impl GitSide {
    pub fn label(&self) -> &str {
        match self {
            Self::Tree { label, .. } => label,
            Self::Index => "INDEX",
            Self::Worktree => "Working Tree",
        }
    }

    pub fn is_worktree(&self) -> bool {
        matches!(self, Self::Worktree)
    }

    pub fn blob_prefix(&self) -> Option<String> {
        match self {
            Self::Tree { rev, .. } => Some(format!("{rev}:")),
            Self::Index => Some(":".into()),
            Self::Worktree => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GitDiffMode {
    /// Working-tree `git status --porcelain=v1 -z -uall` (`contra <repo>`).
    Status,
    /// Explicit `git diff` invocation (`contra --git-diff ...`).
    Diff {
        work_dir: PathBuf,
        raw_diff_args: Vec<OsString>,
        pathspecs: Vec<OsString>,
        include_untracked: bool,
        no_rename_detection: bool,
    },
    /// `HEAD` vs. working tree (including untracked files) across the main repo
    /// and all initialized submodules listed in `.gitmodules`.
    AllSubmodules { no_rename_detection: bool },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitDiffRequest {
    pub repo_root: PathBuf,
    pub left: GitSide,
    pub right: GitSide,
    pub mode: GitDiffMode,
}

/// `--git-diff` CLI specification validated at startup without full diff
/// resolution so normal invocations can resolve revisions in the background
/// while invalid repositories and conflicting flags still fail with exit code 2.
#[derive(Clone, Debug)]
pub struct GitDiffCliSpec {
    pub work_dir: PathBuf,
    pub repo_root: PathBuf,
    pub raw_diff_args: Vec<OsString>,
    pub include_untracked: bool,
    pub all_submodules: bool,
    pub no_rename_detection: bool,
}

impl GitDiffCliSpec {
    pub fn new(
        work_dir: PathBuf,
        raw_diff_args: Vec<OsString>,
        include_untracked: bool,
        all_submodules: bool,
        no_rename_detection: bool,
    ) -> Result<Self, String> {
        validate_git_diff_args(&raw_diff_args)?;
        let repo_root = find_repo_root(&work_dir)?;
        let prescan = prescan_git_diff_args(&raw_diff_args);
        if all_submodules
            && (prescan.is_cached
                || !prescan.positional_before_sep.is_empty()
                || prescan.has_pathspec_after_sep)
        {
            return Err(
                "--all-submodules cannot be combined with revisions, paths, --cached, or --staged."
                    .into(),
            );
        }
        // Only invoke `git rev-parse` eagerly when `--cached`/`--staged` is combined
        // with a range or multiple positional arguments that could form an invalid
        // multi-commit cached diff.
        if prescan.is_cached
            && (prescan.positional_before_sep.len() >= 2
                || prescan
                    .positional_before_sep
                    .iter()
                    .any(|arg| arg.contains("..")))
        {
            let parsed = parse_git_diff_args(&repo_root, &raw_diff_args);
            let _ = resolve_diff_sides(&repo_root, &parsed.revisions, parsed.is_cached)?;
        }
        Ok(Self {
            work_dir,
            repo_root,
            raw_diff_args,
            include_untracked,
            all_submodules,
            no_rename_detection,
        })
    }

    /// Repository root validated during CLI parsing, used for the initial window title.
    pub fn initial_repo_root(&self) -> PathBuf {
        self.repo_root.clone()
    }

    /// Placeholder request used while the background thread resolves revisions
    /// and runs the initial scan.
    pub fn placeholder_request(&self) -> GitDiffRequest {
        let repo_root = self.initial_repo_root();
        if self.all_submodules {
            GitDiffRequest {
                repo_root,
                left: GitSide::Tree {
                    rev: "HEAD".into(),
                    label: "HEAD".into(),
                },
                right: GitSide::Worktree,
                mode: GitDiffMode::AllSubmodules {
                    no_rename_detection: self.no_rename_detection,
                },
            }
        } else {
            GitDiffRequest {
                repo_root,
                left: GitSide::Index,
                right: GitSide::Worktree,
                mode: GitDiffMode::Diff {
                    work_dir: self.work_dir.clone(),
                    raw_diff_args: self.raw_diff_args.clone(),
                    pathspecs: Vec::new(),
                    include_untracked: self.include_untracked,
                    no_rename_detection: self.no_rename_detection,
                },
            }
        }
    }

    pub fn resolve(&self) -> Result<GitDiffRequest, String> {
        GitDiffRequest::from_diff_cli(
            self.work_dir.clone(),
            self.raw_diff_args.clone(),
            self.include_untracked,
            self.all_submodules,
            self.no_rename_detection,
        )
    }
}

impl GitDiffRequest {
    pub fn status(repo_root: PathBuf) -> Self {
        Self {
            repo_root,
            left: GitSide::Tree {
                rev: "HEAD".into(),
                label: "HEAD".into(),
            },
            right: GitSide::Worktree,
            mode: GitDiffMode::Status,
        }
    }

    pub fn from_diff_cli(
        work_dir: PathBuf,
        raw_args: Vec<OsString>,
        include_untracked: bool,
        all_submodules: bool,
        no_rename_detection: bool,
    ) -> Result<Self, String> {
        validate_git_diff_args(&raw_args)?;
        let repo_root = find_repo_root(&work_dir)?;
        let parsed = parse_git_diff_args(&repo_root, &raw_args);
        let no_renames = no_rename_detection || parsed.no_renames;

        if all_submodules {
            if !parsed.revisions.is_empty() || !parsed.pathspecs.is_empty() || parsed.is_cached {
                return Err(
                    "--all-submodules cannot be combined with revisions, paths, --cached, or --staged."
                        .into(),
                );
            }
            return Ok(Self {
                repo_root,
                left: GitSide::Tree {
                    rev: "HEAD".into(),
                    label: "HEAD".into(),
                },
                right: GitSide::Worktree,
                mode: GitDiffMode::AllSubmodules {
                    no_rename_detection: no_renames,
                },
            });
        }

        let (left, right) = resolve_diff_sides(&repo_root, &parsed.revisions, parsed.is_cached)?;

        Ok(Self {
            repo_root,
            left,
            right,
            mode: GitDiffMode::Diff {
                work_dir,
                raw_diff_args: raw_args,
                pathspecs: parsed.pathspecs,
                include_untracked,
                no_rename_detection: no_renames,
            },
        })
    }

    pub fn tab_title(&self) -> String {
        let name = crate::path_display_name(&self.repo_root);
        match &self.mode {
            GitDiffMode::Status => format!("git: {name}"),
            GitDiffMode::AllSubmodules { .. } => format!("git: {name} (all submodules)"),
            GitDiffMode::Diff { .. } => {
                format!(
                    "git: {} <> {}",
                    short_side_label(&self.left),
                    short_side_label(&self.right)
                )
            }
        }
    }
}

fn short_side_label(side: &GitSide) -> String {
    match side {
        GitSide::Tree { rev, label } => {
            if rev == EMPTY_TREE_SHA {
                "(empty)".into()
            } else if label.len() == 40 && label.bytes().all(|b| b.is_ascii_hexdigit()) {
                label[..10].to_owned()
            } else {
                label.clone()
            }
        }
        GitSide::Index => "INDEX".into(),
        GitSide::Worktree => "Worktree".into(),
    }
}

fn tree_side(rev: String) -> GitSide {
    let label = if rev == EMPTY_TREE_SHA {
        "(empty tree)".into()
    } else {
        rev.clone()
    };
    GitSide::Tree { rev, label }
}

#[derive(Debug, Default)]
struct PrescannedDiffArgs<'a> {
    is_cached: bool,
    positional_before_sep: Vec<&'a str>,
    has_pathspec_after_sep: bool,
}

/// If `args[i]` is a `git diff` option token (short or long flag, excluding bare
/// `-` and `--`), returns `Some((arg_str, next_index))` advancing past any value
/// consumed by that flag; otherwise returns `None`.
fn step_git_diff_option(args: &[OsString], i: usize) -> Option<(&str, usize)> {
    let s = args.get(i)?.to_str()?;
    if !s.starts_with('-') || s == "-" || s == "--" {
        return None;
    }
    let advance = if !s.starts_with("--") {
        let takes_next = scan_short_flag_cluster(s).unwrap_or(false);
        if takes_next { 2 } else { 1 }
    } else if OPTIONS_WITH_ARGS.contains(&s) {
        2
    } else {
        1
    };
    Some((s, i + advance))
}

fn prescan_git_diff_args<'a>(args: &'a [OsString]) -> PrescannedDiffArgs<'a> {
    let mut out = PrescannedDiffArgs::default();
    let mut i = 0usize;
    let mut in_paths = false;
    while i < args.len() {
        let arg = &args[i];
        if in_paths {
            out.has_pathspec_after_sep = true;
            break;
        }
        if arg == "--" {
            in_paths = true;
            i += 1;
            continue;
        }
        if let Some((s, next_i)) = step_git_diff_option(args, i) {
            if matches!(s, "--cached" | "--staged") {
                out.is_cached = true;
            }
            i = next_i;
            continue;
        }
        if let Some(s) = arg.to_str() {
            out.positional_before_sep.push(s);
            i += 1;
            continue;
        }
        // Non-UTF-8 positional argument (treated as a pathspec).
        out.has_pathspec_after_sep = true;
        i += 1;
    }
    out
}

#[derive(Debug, Default)]
struct ParsedDiffArgs {
    revisions: Vec<String>,
    pathspecs: Vec<OsString>,
    is_cached: bool,
    no_renames: bool,
}

fn parse_git_diff_args(repo_root: &Path, args: &[OsString]) -> ParsedDiffArgs {
    let mut out = ParsedDiffArgs::default();
    let mut i = 0usize;
    let mut in_paths = false;
    while i < args.len() {
        let arg = &args[i];
        if in_paths {
            out.pathspecs.push(arg.clone());
            i += 1;
            continue;
        }
        if arg == "--" {
            in_paths = true;
            i += 1;
            continue;
        }
        if let Some((s, next_i)) = step_git_diff_option(args, i) {
            if matches!(s, "--cached" | "--staged") {
                out.is_cached = true;
            } else if matches!(s, "--no-renames" | "--no-rename-detection") {
                out.no_renames = true;
            }
            i = next_i;
            continue;
        }
        if let Some(s) = arg.to_str() {
            let has_range = out
                .revisions
                .iter()
                .any(|r| r.contains("..") || r.contains("..."));
            if out.revisions.len() < 2 && !has_range && is_valid_rev_or_range(repo_root, s) {
                out.revisions.push(s.to_owned());
                i += 1;
                continue;
            }
        }
        in_paths = true;
        out.pathspecs.push(arg.clone());
        i += 1;
    }
    out
}

fn is_valid_rev(repo_root: &Path, rev: &str) -> bool {
    if rev.is_empty() {
        return true;
    }
    if rev.starts_with('-') {
        return false;
    }
    git_command(repo_root)
        .args(["rev-parse", "--verify", "--quiet", rev])
        .output()
        .is_ok_and(|o| o.status.success())
}

fn is_valid_rev_or_range(repo_root: &Path, arg: &str) -> bool {
    if arg.is_empty() {
        return false;
    }
    if let Some((left, right)) = arg.split_once("...").or_else(|| arg.split_once("..")) {
        if left.is_empty() && right.is_empty() {
            return false;
        }
        is_valid_rev(repo_root, left) && is_valid_rev(repo_root, right)
    } else {
        is_valid_rev(repo_root, arg)
    }
}

fn resolve_diff_sides(
    repo_root: &Path,
    revisions: &[String],
    is_cached: bool,
) -> Result<(GitSide, GitSide), String> {
    let (left, right) = match revisions.len() {
        0 => {
            if is_cached {
                (tree_side("HEAD".into()), GitSide::Index)
            } else {
                (GitSide::Index, GitSide::Worktree)
            }
        }
        1 => {
            let rev = &revisions[0];
            if let Some((l, r)) = rev.split_once("...") {
                let left_ref = if l.is_empty() { "HEAD" } else { l };
                let right_ref = if r.is_empty() { "HEAD" } else { r };
                let base = run_merge_base(repo_root, left_ref, right_ref)?;
                (
                    GitSide::Tree {
                        rev: base,
                        label: format!("{left_ref}...{right_ref} (base)"),
                    },
                    tree_side(right_ref.to_owned()),
                )
            } else if let Some((l, r)) = rev.split_once("..") {
                let left_ref = if l.is_empty() { "HEAD" } else { l };
                let right_ref = if r.is_empty() { "HEAD" } else { r };
                (
                    tree_side(left_ref.to_owned()),
                    tree_side(right_ref.to_owned()),
                )
            } else if is_cached {
                (tree_side(rev.clone()), GitSide::Index)
            } else {
                (tree_side(rev.clone()), GitSide::Worktree)
            }
        }
        _ => (
            tree_side(revisions[0].clone()),
            tree_side(revisions[1].clone()),
        ),
    };

    if is_cached && !matches!(right, GitSide::Index) {
        return Err(format!(
            "Only one commit can be given with --cached or --staged (got '{}' and '{}').",
            left.label(),
            right.label()
        ));
    }
    Ok((left, right))
}

fn run_merge_base(repo_root: &Path, left: &str, right: &str) -> Result<String, String> {
    let output = git_command(repo_root)
        .args(["merge-base", left, right])
        .output()
        .map_err(|err| format!("Failed to run git merge-base: {err}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr.trim();
        return Err(if detail.is_empty() {
            "git merge-base failed (no common ancestor).".into()
        } else {
            format!("git merge-base failed: {detail}")
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GitStatusKind {
    Modified,
    Added,
    Deleted,
    Renamed,
    Copied,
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
            Self::Copied => "Copied",
            Self::Untracked => "Untracked",
            Self::Conflicted => "Conflicted",
            Self::Other => "Changed",
        }
    }

    fn status_bit(&self) -> u8 {
        match self {
            Self::Modified | Self::Renamed | Self::Copied | Self::Other => MASK_MODIFIED,
            Self::Added | Self::Untracked => MASK_ADDED,
            Self::Deleted => MASK_DELETED,
            Self::Conflicted => MASK_CONFLICTED,
        }
    }

    fn dir_priority(&self) -> u8 {
        match self {
            Self::Conflicted => 4,
            Self::Modified | Self::Renamed | Self::Copied | Self::Other => 3,
            Self::Deleted => 2,
            Self::Added | Self::Untracked => 1,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitEntry {
    pub repo_root: PathBuf,
    pub tree_path: PathBuf,
    pub rel_path: PathBuf,
    pub orig_path: Option<PathBuf>,
    pub status_code: String,
    pub similarity: Option<u8>,
    pub kind: GitStatusKind,
    pub left_present: bool,
    pub right_present: bool,
    /// `true` when `git diff --raw` reported mode `120000` (symlink) on the right
    /// side; always `false` for worktree-right `git status` / untracked entries.
    pub right_is_symlink: bool,
}

impl GitEntry {
    pub fn display_path(&self) -> String {
        match &self.orig_path {
            Some(orig) => {
                // Prefix orig with the same submodule prefix as tree_path when present.
                let rel_len = self.rel_path.components().count();
                let tree_comps: Vec<_> = self.tree_path.components().collect();
                let orig_display_path = if tree_comps.len() > rel_len {
                    let prefix: PathBuf = tree_comps[..tree_comps.len() - rel_len]
                        .iter()
                        .collect();
                    prefix.join(orig)
                } else {
                    orig.clone()
                };
                format!("{} -> {}", orig_display_path.display(), self.tree_path.display())
            }
            None => self.tree_path.display().to_string(),
        }
    }

    /// Formats the leaf filename in the tree view, appending the source path or
    /// filename when the entry is a rename or copy.
    pub fn tree_leaf_label(&self, leaf_name: &str) -> String {
        let Some(orig) = &self.orig_path else {
            return leaf_name.to_owned();
        };
        let same_parent = orig.parent() == self.rel_path.parent();
        let orig_label = if same_parent {
            orig.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| orig.display().to_string())
        } else {
            orig.display().to_string()
        };
        format!("{leaf_name} (<- {orig_label})")
    }

    pub fn status_label(&self) -> String {
        match (self.kind.label(), self.similarity) {
            (label, Some(pct)) => format!("{label} {pct}%"),
            (label, None) => label.to_owned(),
        }
    }

    pub fn left_path(&self) -> &Path {
        self.orig_path.as_deref().unwrap_or(&self.rel_path)
    }

    pub fn abs_worktree_path(&self) -> PathBuf {
        self.repo_root.join(&self.rel_path)
    }

    /// Returns `true` when this entry can be reverted from `left` into the working
    /// tree. Copies (`C`) are excluded because the destination path did not exist on
    /// the left side, and conflicted entries cannot be restored from `GitSide::Index`
    /// because stage 0 does not exist for unmerged paths.
    pub fn can_revert(&self, left: &GitSide) -> bool {
        self.left_present
            && !matches!(self.kind, GitStatusKind::Copied)
            && !(matches!(self.kind, GitStatusKind::Conflicted) && matches!(left, GitSide::Index))
    }

    pub fn can_delete(&self) -> bool {
        self.right_present
    }
}

#[derive(Clone, Debug)]
pub struct GitTreeNode {
    pub name: String,
    pub tree_path: PathBuf,
    pub is_dir: bool,
    pub entry_idx: Option<usize>,
    pub kind: GitStatusKind,
    pub children: Vec<GitTreeNode>,
    descendant_mask: u8,
}

#[derive(Clone, Debug)]
pub struct FlatGitRow {
    pub tree_path: PathBuf,
    pub name: String,
    pub depth: usize,
    pub is_dir: bool,
    pub expanded: bool,
    pub kind: GitStatusKind,
    pub entry_idx: Option<usize>,
}

#[derive(Clone, Copy, Debug)]
pub struct GitTreeFilter<'a> {
    pub show_modified: bool,
    pub show_added: bool,
    pub show_deleted: bool,
    pub show_conflicted: bool,
    pub query: &'a str,
}

impl GitTreeFilter<'_> {
    fn mask(&self) -> u8 {
        let mut mask = 0u8;
        if self.show_modified {
            mask |= MASK_MODIFIED;
        }
        if self.show_added {
            mask |= MASK_ADDED;
        }
        if self.show_deleted {
            mask |= MASK_DELETED;
        }
        if self.show_conflicted {
            mask |= MASK_CONFLICTED;
        }
        mask
    }

    fn matches_entry(&self, entry: &GitEntry, query_lower: &str) -> bool {
        let kind_ok = (entry.kind.status_bit() & self.mask()) != 0;
        kind_ok
            && (query_lower.is_empty()
                || entry.display_path().to_lowercase().contains(query_lower))
    }
}

struct BuildDirNode {
    name: String,
    tree_path: PathBuf,
    dirs: HashMap<OsString, BuildDirNode>,
    files: Vec<GitTreeNode>,
}

impl BuildDirNode {
    fn new(name: String, tree_path: PathBuf) -> Self {
        Self {
            name,
            tree_path,
            dirs: HashMap::new(),
            files: Vec::new(),
        }
    }

    fn insert(&mut self, components: &[OsString], entry_idx: usize, kind: &GitStatusKind) {
        let seg = &components[0];
        let path = self.tree_path.join(seg);
        if components.len() == 1 {
            self.files.push(GitTreeNode {
                name: seg.to_string_lossy().into_owned(),
                tree_path: path,
                is_dir: false,
                entry_idx: Some(entry_idx),
                kind: kind.clone(),
                children: Vec::new(),
                descendant_mask: kind.status_bit(),
            });
            return;
        }
        let child = self.dirs.entry(seg.clone()).or_insert_with(|| {
            BuildDirNode::new(seg.to_string_lossy().into_owned(), path)
        });
        child.insert(&components[1..], entry_idx, kind);
    }

    fn into_children(self) -> Vec<GitTreeNode> {
        let mut nodes = Vec::with_capacity(self.dirs.len() + self.files.len());
        for (_, dir) in self.dirs {
            nodes.push(dir.into_tree_node());
        }
        nodes.extend(self.files);
        nodes
    }

    fn into_tree_node(self) -> GitTreeNode {
        let Self {
            name,
            tree_path,
            dirs,
            files,
        } = self;
        let mut children = Vec::with_capacity(dirs.len() + files.len());
        for (_, dir) in dirs {
            children.push(dir.into_tree_node());
        }
        children.extend(files);
        GitTreeNode {
            name,
            tree_path,
            is_dir: true,
            entry_idx: None,
            kind: GitStatusKind::Other,
            children,
            descendant_mask: 0,
        }
    }
}

pub fn build_git_tree(entries: &[GitEntry]) -> Vec<GitTreeNode> {
    let mut root = BuildDirNode::new(String::new(), PathBuf::new());
    for (idx, entry) in entries.iter().enumerate() {
        let components: Vec<OsString> = entry
            .tree_path
            .components()
            .filter_map(|c| match c {
                Component::Normal(seg) => Some(seg.to_os_string()),
                _ => None,
            })
            .collect();
        if components.is_empty() {
            continue;
        }
        root.insert(&components, idx, &entry.kind);
    }
    let mut roots = root.into_children();
    finalize_git_tree(&mut roots);
    roots
}

fn finalize_git_tree(nodes: &mut [GitTreeNode]) -> (u8, Option<GitStatusKind>) {
    nodes.sort_by_cached_key(|n| (!n.is_dir, n.name.to_lowercase(), n.name.clone()));
    let mut union_mask = 0u8;
    let mut best_kind: Option<GitStatusKind> = None;
    for node in nodes.iter_mut() {
        if node.is_dir {
            let (child_mask, child_kind) = finalize_git_tree(&mut node.children);
            node.descendant_mask = child_mask;
            if let Some(k) = child_kind {
                node.kind = k;
            }
        }
        union_mask |= node.descendant_mask;
        if best_kind
            .as_ref()
            .is_none_or(|cur| node.kind.dir_priority() > cur.dir_priority())
        {
            best_kind = Some(node.kind.clone());
        }
    }
    (union_mask, best_kind)
}

pub fn collect_initial_expanded_dirs(nodes: &[GitTreeNode], out: &mut HashSet<PathBuf>) {
    for node in nodes {
        if out.len() >= AUTO_EXPAND_LIMIT {
            return;
        }
        if node.is_dir {
            out.insert(node.tree_path.clone());
            collect_initial_expanded_dirs(&node.children, out);
        }
    }
}

pub fn collect_all_git_dir_paths(nodes: &[GitTreeNode], out: &mut HashSet<PathBuf>) {
    for node in nodes {
        if node.is_dir {
            out.insert(node.tree_path.clone());
            collect_all_git_dir_paths(&node.children, out);
        }
    }
}

pub fn flatten_git_tree(
    nodes: &[GitTreeNode],
    entries: &[GitEntry],
    expanded: &HashSet<PathBuf>,
    filter: &GitTreeFilter<'_>,
) -> Vec<FlatGitRow> {
    let query_lower = filter.query.trim().to_lowercase();
    let mut rows = Vec::new();
    flatten_git_slice(nodes, entries, 0, expanded, filter, &query_lower, &mut rows);
    rows
}

fn flatten_git_slice(
    nodes: &[GitTreeNode],
    entries: &[GitEntry],
    depth: usize,
    expanded: &HashSet<PathBuf>,
    filter: &GitTreeFilter<'_>,
    query_lower: &str,
    out: &mut Vec<FlatGitRow>,
) -> bool {
    let fmask = filter.mask();
    let mut any_added = false;
    for node in nodes {
        if node.descendant_mask & fmask == 0 {
            continue;
        }
        if node.is_dir {
            let is_expanded = expanded.contains(&node.tree_path);
            let insert_pos = out.len();
            out.push(FlatGitRow {
                tree_path: node.tree_path.clone(),
                name: node.name.clone(),
                depth,
                is_dir: true,
                expanded: is_expanded,
                kind: node.kind.clone(),
                entry_idx: None,
            });
            let child_visible = if is_expanded || !query_lower.is_empty() {
                flatten_git_slice(
                    &node.children,
                    entries,
                    depth + 1,
                    expanded,
                    filter,
                    query_lower,
                    out,
                )
            } else {
                true
            };
            if child_visible {
                out[insert_pos].expanded = is_expanded || !query_lower.is_empty();
                any_added = true;
            } else {
                out.pop();
            }
        } else if let Some(idx) = node.entry_idx {
            if filter.matches_entry(&entries[idx], query_lower) {
                out.push(FlatGitRow {
                    tree_path: node.tree_path.clone(),
                    name: node.name.clone(),
                    depth,
                    is_dir: false,
                    expanded: false,
                    kind: node.kind.clone(),
                    entry_idx: Some(idx),
                });
                any_added = true;
            }
        }
    }
    any_added
}

/// Returns `true` if any filtered entry inside `dir_path` satisfies `predicate`,
/// short-circuiting without allocating a result vector.
pub fn any_matching_dir_entry<F>(
    nodes: &[GitTreeNode],
    entries: &[GitEntry],
    dir_path: &Path,
    filter: &GitTreeFilter<'_>,
    predicate: &F,
) -> bool
where
    F: Fn(&GitEntry) -> bool,
{
    let Some(dir_node) = find_dir_node(nodes, dir_path) else {
        return false;
    };
    let query_lower = if filter.query.trim().is_empty() {
        String::new()
    } else {
        filter.query.trim().to_lowercase()
    };
    any_matching_subtree(&dir_node.children, entries, filter, &query_lower, predicate)
}

fn any_matching_subtree<F>(
    nodes: &[GitTreeNode],
    entries: &[GitEntry],
    filter: &GitTreeFilter<'_>,
    query_lower: &str,
    predicate: &F,
) -> bool
where
    F: Fn(&GitEntry) -> bool,
{
    let fmask = filter.mask();
    for node in nodes {
        if node.descendant_mask & fmask == 0 {
            continue;
        }
        if node.is_dir {
            if any_matching_subtree(&node.children, entries, filter, query_lower, predicate) {
                return true;
            }
        } else if let Some(idx) = node.entry_idx {
            let entry = &entries[idx];
            if filter.matches_entry(entry, query_lower) && predicate(entry) {
                return true;
            }
        }
    }
    false
}

/// Collects indices of all filtered entries inside `dir_path` so folder-level
/// revert/delete actions operate only on entries currently matching the view.
pub fn collect_matching_dir_entries(
    nodes: &[GitTreeNode],
    entries: &[GitEntry],
    dir_path: &Path,
    filter: &GitTreeFilter<'_>,
) -> Vec<usize> {
    let query_lower = filter.query.trim().to_lowercase();
    let mut out = Vec::new();
    if let Some(dir_node) = find_dir_node(nodes, dir_path) {
        collect_matching_subtree(&dir_node.children, entries, filter, &query_lower, &mut out);
    }
    out
}

fn find_dir_node<'a>(nodes: &'a [GitTreeNode], dir_path: &Path) -> Option<&'a GitTreeNode> {
    for node in nodes {
        if node.is_dir {
            if node.tree_path == dir_path {
                return Some(node);
            }
            if dir_path.starts_with(&node.tree_path) {
                if let Some(found) = find_dir_node(&node.children, dir_path) {
                    return Some(found);
                }
            }
        }
    }
    None
}

fn collect_matching_subtree(
    nodes: &[GitTreeNode],
    entries: &[GitEntry],
    filter: &GitTreeFilter<'_>,
    query_lower: &str,
    out: &mut Vec<usize>,
) {
    let fmask = filter.mask();
    for node in nodes {
        if node.descendant_mask & fmask == 0 {
            continue;
        }
        if node.is_dir {
            collect_matching_subtree(&node.children, entries, filter, query_lower, out);
        } else if let Some(idx) = node.entry_idx {
            if filter.matches_entry(&entries[idx], query_lower) {
                out.push(idx);
            }
        }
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

/// Creates a `git` command pinned to the C locale and isolated from inherited
/// repo-pinning variables (`GIT_DIR`, `GIT_WORK_TREE`, etc.) so `-C <dir>`
/// always targets the intended repository even when launched from hooks or aliases.
pub(crate) fn git_command(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    crate::clear_inherited_gl_fallback(&mut cmd);
    cmd.env("LC_ALL", "C")
        .env_remove("LANGUAGE")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
        .env_remove("GIT_PREFIX")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .arg("-C")
        .arg(dir);
    cmd
}

/// Creates a `git` command with literal pathspec semantics so repository paths
/// containing glob characters (`*`, `?`, `[...]`) or leading `:` match only exact
/// paths, clearing conflicting inherited pathspec variables first.
pub(crate) fn git_literal_command(dir: &Path) -> Command {
    let mut cmd = git_command(dir);
    cmd.env_remove("GIT_GLOB_PATHSPECS")
        .env_remove("GIT_NOGLOB_PATHSPECS")
        .env_remove("GIT_ICASE_PATHSPECS")
        .env("GIT_LITERAL_PATHSPECS", "1");
    cmd
}

/// Splits `paths` into batches bounded by both item count and total path bytes
/// so git invocations stay well below OS argv limits (including Windows' 32 KiB
/// `CreateProcessW` cap).
fn chunk_paths_for_argv<'a>(paths: &'a [&'a Path]) -> Vec<&'a [&'a Path]> {
    const MAX_PATHS_PER_CALL: usize = 256;
    const MAX_BYTES_PER_CALL: usize = 16 * 1024;
    let mut chunks = Vec::new();
    let mut start = 0;
    while start < paths.len() {
        let mut end = start;
        let mut bytes = 0usize;
        while end < paths.len() && (end - start) < MAX_PATHS_PER_CALL {
            let len = paths[end].as_os_str().len().saturating_add(4);
            if end > start && bytes + len > MAX_BYTES_PER_CALL {
                break;
            }
            bytes += len;
            end += 1;
        }
        chunks.push(&paths[start..end]);
        start = end;
    }
    chunks
}

pub struct GitScanResult {
    pub resolved_request: Option<GitDiffRequest>,
    pub entries: Result<Vec<GitEntry>, String>,
    pub tree: Vec<GitTreeNode>,
    pub header_summary: Option<String>,
    pub elapsed_ms: f32,
    pub cancelled: bool,
}

pub struct GitScanHandle {
    pub rx: Receiver<GitScanResult>,
    pub cancel: Arc<LfsCancelToken>,
}

impl GitScanHandle {
    pub fn cancel(&self) {
        self.cancel.cancel();
    }
}

impl Drop for GitScanHandle {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[cfg(any(test, windows))]
fn is_windows_reserved_component(component: &str) -> bool {
    if component.ends_with('.') || component.ends_with(' ') {
        return true;
    }
    let stem = component
        .split('.')
        .next()
        .unwrap_or(component)
        .trim_end_matches(' ');
    let upper = stem.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

/// Strips a Windows verbatim path prefix (`\\?\C:\...` or `\\?\UNC\server\share\...`)
/// when the resulting Win32 path is safe under `MAX_PATH` and contains no reserved
/// device names or trailing dots/spaces, so user-visible repo roots and `git -C`
/// arguments stay readable.
#[cfg(any(test, windows))]
fn strip_windows_verbatim_str(raw: &str) -> Option<String> {
    const WINDOWS_MAX_PATH: usize = 260;
    let (candidate, components_str) = if let Some(unc_rest) = raw.strip_prefix(r"\\?\UNC\") {
        if unc_rest.is_empty() {
            return None;
        }
        (format!(r"\\{unc_rest}"), unc_rest)
    } else {
        let rest = raw.strip_prefix(r"\\?\")?;
        let bytes = rest.as_bytes();
        if bytes.len() < 3
            || !bytes[0].is_ascii_alphabetic()
            || bytes[1] != b':'
            || (bytes[2] != b'\\' && bytes[2] != b'/')
        {
            return None;
        }
        (rest.to_owned(), &rest[3..])
    };

    if candidate.len() >= WINDOWS_MAX_PATH {
        return None;
    }
    if components_str
        .split(['\\', '/'])
        .filter(|c| !c.is_empty())
        .any(is_windows_reserved_component)
    {
        return None;
    }
    Some(candidate)
}

#[cfg(windows)]
fn normalize_canonical_path(path: PathBuf) -> PathBuf {
    path.to_str()
        .and_then(strip_windows_verbatim_str)
        .map(PathBuf::from)
        .unwrap_or(path)
}

#[cfg(not(windows))]
fn normalize_canonical_path(path: PathBuf) -> PathBuf {
    path
}

const GIT_PATH_OVERRIDE_ENVS: &[&str] = &["GIT_DIR", "GIT_WORK_TREE", "GIT_CEILING_DIRECTORIES"];

fn has_git_path_override_env() -> bool {
    GIT_PATH_OVERRIDE_ENVS
        .iter()
        .any(|var| std::env::var_os(var).is_some_and(|v| !v.is_empty()))
}

/// Fast pure-Rust repository root lookup that walks ancestors for a `.git`
/// directory or gitfile without spawning a `git` subprocess. Returns `None`
/// when Git path overrides (`GIT_DIR`, `GIT_WORK_TREE`, `GIT_CEILING_DIRECTORIES`)
/// are active, when `path` is inside `.git`, or when no `.git` marker is found.
pub fn find_repo_root_fast(path: &Path) -> Option<PathBuf> {
    if has_git_path_override_env() {
        return None;
    }
    let dir = if path.is_dir() {
        path
    } else {
        path.parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
    };
    let canon = normalize_canonical_path(dir.canonicalize().ok()?);
    if canon
        .components()
        .any(|c| matches!(c, std::path::Component::Normal(name) if name == ".git"))
    {
        return None;
    }
    for ancestor in canon.ancestors() {
        if ancestor.join(".git").exists() {
            return Some(ancestor.to_path_buf());
        }
    }
    None
}

fn find_repo_root_via_git(path: &Path) -> Result<PathBuf, String> {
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
        return Err(format!(
            "Not a Git repository ({}): {}",
            path.display(),
            stderr.trim()
        ));
    }
    let raw = trim_trailing_newlines(&output.stdout);
    Ok(bytes_to_path_buf(raw))
}

/// Returns `Some(repo_root)` when `path` exists inside a Git working tree, or `None`
/// otherwise. Avoids spawning `git` outside repositories unless Git path
/// environment overrides (`GIT_DIR`, `GIT_WORK_TREE`, `GIT_CEILING_DIRECTORIES`)
/// are active.
pub fn try_find_repo_root(path: &Path) -> Option<PathBuf> {
    if !path.exists() {
        return None;
    }
    if has_git_path_override_env() {
        find_repo_root_via_git(path).ok()
    } else {
        find_repo_root_fast(path)
    }
}

pub fn find_repo_root(path: &Path) -> Result<PathBuf, String> {
    if let Some(root) = find_repo_root_fast(path) {
        return Ok(root);
    }
    find_repo_root_via_git(path)
}

pub fn repo_relative_path(repo_root: &Path, file_path: &Path) -> Result<PathBuf, String> {
    let abs_root = repo_root
        .canonicalize()
        .unwrap_or_else(|_| repo_root.to_path_buf());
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
        _ => file_path
            .canonicalize()
            .unwrap_or_else(|_| file_path.to_path_buf()),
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

pub fn spawn_git_scan(ctx: egui::Context, request: GitDiffRequest) -> GitScanHandle {
    spawn_git_scan_with_notifier(crate::RepaintNotifier::from_ctx(ctx), request)
}

pub fn spawn_git_scan_with_notifier(
    notifier: crate::RepaintNotifier,
    request: GitDiffRequest,
) -> GitScanHandle {
    let (tx, rx) = mpsc::channel();
    let cancel = Arc::new(LfsCancelToken::new());
    let worker_cancel = Arc::clone(&cancel);
    let _ = thread::Builder::new()
        .name("contra-git-scan".into())
        .spawn(move || {
            let started = Instant::now();
            let header_summary = resolve_header_summary(&request, &worker_cancel);
            let (entries, tree, cancelled) = match run_git_scan_cancellable(&request, &worker_cancel)
            {
                Ok(Some(entries)) => {
                    let tree = build_git_tree(&entries);
                    (Ok(entries), tree, false)
                }
                Ok(None) => (Ok(Vec::new()), Vec::new(), true),
                Err(err) => (Err(err), Vec::new(), worker_cancel.is_cancelled()),
            };
            let _ = tx.send(GitScanResult {
                resolved_request: None,
                entries,
                tree,
                header_summary,
                elapsed_ms: started.elapsed().as_secs_f32() * 1000.0,
                cancelled,
            });
            notifier.request_repaint();
        });
    GitScanHandle { rx, cancel }
}

/// Resolves a `--git-diff` CLI specification and runs the scan on a single
/// background thread so `git rev-parse` / `merge-base` never block window startup.
pub fn spawn_deferred_git_diff_scan(
    notifier: crate::RepaintNotifier,
    spec: GitDiffCliSpec,
) -> GitScanHandle {
    let (tx, rx) = mpsc::channel();
    let cancel = Arc::new(LfsCancelToken::new());
    let worker_cancel = Arc::clone(&cancel);
    let _ = thread::Builder::new()
        .name("contra-git-scan".into())
        .spawn(move || {
            let started = Instant::now();
            let result = if worker_cancel.is_cancelled() {
                GitScanResult {
                    resolved_request: None,
                    entries: Ok(Vec::new()),
                    tree: Vec::new(),
                    header_summary: None,
                    elapsed_ms: started.elapsed().as_secs_f32() * 1000.0,
                    cancelled: true,
                }
            } else {
                match spec.resolve() {
                    Ok(request) => {
                        let header_summary = resolve_header_summary(&request, &worker_cancel);
                        let (entries, tree, cancelled) =
                            match run_git_scan_cancellable(&request, &worker_cancel) {
                                Ok(Some(entries)) => {
                                    let tree = build_git_tree(&entries);
                                    (Ok(entries), tree, false)
                                }
                                Ok(None) => (Ok(Vec::new()), Vec::new(), true),
                                Err(err) => (Err(err), Vec::new(), worker_cancel.is_cancelled()),
                            };
                        GitScanResult {
                            resolved_request: Some(request),
                            entries,
                            tree,
                            header_summary,
                            elapsed_ms: started.elapsed().as_secs_f32() * 1000.0,
                            cancelled,
                        }
                    }
                    Err(err) => GitScanResult {
                        resolved_request: None,
                        entries: Err(err),
                        tree: Vec::new(),
                        header_summary: None,
                        elapsed_ms: started.elapsed().as_secs_f32() * 1000.0,
                        cancelled: worker_cancel.is_cancelled(),
                    },
                }
            };
            let _ = tx.send(result);
            notifier.request_repaint();
        });
    GitScanHandle { rx, cancel }
}

const CANCEL_WAIT_POLL_INTERVAL: Duration = Duration::from_millis(10);
const SUBPROCESS_STDERR_CAP: usize = 64 * 1024;
const SUBPROCESS_STDERR_DRAIN_WAIT: Duration = Duration::from_millis(250);

/// Waits for a registered child process while keeping cancellation atomic with
/// `active_pids` cleanup so PIDs are never killed after being reaped.
fn wait_cancellable_child(
    cancel: &LfsCancelToken,
    child: &mut std::process::Child,
) -> io::Result<Option<std::process::ExitStatus>> {
    loop {
        if cancel.is_cancelled() {
            cancel.terminate_and_clear(child);
            return Ok(None);
        }
        match cancel.try_wait_and_clear(child) {
            Ok(Some(status)) => {
                if cancel.is_cancelled() {
                    return Ok(None);
                }
                return Ok(Some(status));
            }
            Ok(None) => thread::sleep(CANCEL_WAIT_POLL_INTERVAL),
            Err(err) => {
                cancel.terminate_and_clear(child);
                return Err(err);
            }
        }
    }
}

fn run_cancellable_output(
    cmd: &mut Command,
    cancel: &LfsCancelToken,
) -> io::Result<Option<std::process::Output>> {
    if cancel.is_cancelled() {
        return Ok(None);
    }
    configure_isolated_process_group(cmd);
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn()?;
    if !cancel.register_pid(child.id()) {
        cancel.terminate_and_clear(&mut child);
        return Ok(None);
    }
    let stderr_collector = child
        .stderr
        .take()
        .and_then(|stderr| spawn_stderr_collector(stderr, SUBPROCESS_STDERR_CAP));
    let mut stdout = Vec::new();
    if let Some(mut pipe) = child.stdout.take() {
        if let Err(err) = pipe.read_to_end(&mut stdout) {
            drop(pipe);
            cancel.terminate_and_clear(&mut child);
            if cancel.is_cancelled() {
                return Ok(None);
            }
            return Err(err);
        }
    }
    let Some(status) = wait_cancellable_child(cancel, &mut child)? else {
        return Ok(None);
    };
    let stderr = finish_stderr(
        stderr_collector,
        SUBPROCESS_STDERR_CAP,
        SUBPROCESS_STDERR_DRAIN_WAIT,
    );
    Ok(Some(std::process::Output {
        status,
        stdout,
        stderr,
    }))
}

fn resolve_header_summary(request: &GitDiffRequest, cancel: &LfsCancelToken) -> Option<String> {
    let target_rev = match (&request.left, &request.right) {
        (_, GitSide::Tree { rev, .. }) if rev != EMPTY_TREE_SHA => Some(rev.as_str()),
        (GitSide::Tree { rev, .. }, _) if rev != EMPTY_TREE_SHA && rev != "HEAD" => {
            Some(rev.as_str())
        }
        _ => None,
    }?;
    let mut cmd = git_command(&request.repo_root);
    cmd.args(["log", "-1", "--no-show-signature", "--format=%h %s", target_rev, "--"]);
    let output = run_cancellable_output(&mut cmd, cancel).ok()??;
    if !output.status.success() {
        return None;
    }
    let line = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!line.is_empty()).then_some(line)
}

#[cfg(test)]
pub fn run_git_scan(request: &GitDiffRequest) -> Result<Vec<GitEntry>, String> {
    let cancel = LfsCancelToken::new();
    run_git_scan_cancellable(request, &cancel).map(|opt| opt.unwrap_or_default())
}

fn run_git_scan_cancellable(
    request: &GitDiffRequest,
    cancel: &LfsCancelToken,
) -> Result<Option<Vec<GitEntry>>, String> {
    if cancel.is_cancelled() {
        return Ok(None);
    }
    match &request.mode {
        GitDiffMode::Status => run_git_status_cancellable(&request.repo_root, cancel),
        GitDiffMode::Diff {
            work_dir,
            raw_diff_args,
            pathspecs,
            include_untracked,
            no_rename_detection,
        } => {
            let Some(mut entries) = run_git_diff_raw(
                &request.repo_root,
                work_dir,
                Path::new(""),
                raw_diff_args,
                *no_rename_detection,
                cancel,
            )?
            else {
                return Ok(None);
            };
            if *include_untracked
                && request.right.is_worktree()
                && !append_untracked_entries(
                    &request.repo_root,
                    work_dir,
                    Path::new(""),
                    pathspecs,
                    &mut entries,
                    cancel,
                )?
            {
                return Ok(None);
            }
            Ok(Some(entries))
        }
        GitDiffMode::AllSubmodules {
            no_rename_detection,
        } => run_all_submodules_scan(&request.repo_root, *no_rename_detection, cancel),
    }
}

#[cfg(test)]
fn run_git_status(repo_root: &Path) -> Result<Vec<GitEntry>, String> {
    let cancel = LfsCancelToken::new();
    run_git_status_cancellable(repo_root, &cancel).map(|opt| opt.unwrap_or_default())
}

fn run_git_status_cancellable(
    repo_root: &Path,
    cancel: &LfsCancelToken,
) -> Result<Option<Vec<GitEntry>>, String> {
    let mut cmd = git_command(repo_root);
    cmd.args([
        "status",
        "--porcelain=v1",
        "-z",
        "-uall",
        "--ignore-submodules=all",
    ]);
    let Some(output) = run_cancellable_output(&mut cmd, cancel)
        .map_err(|err| format!("Failed to invoke git status: {err}"))?
    else {
        return Ok(None);
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("git status failed: {}", stderr.trim()));
    }
    let mut entries = parse_porcelain_z(repo_root, &output.stdout);
    let gitlinks = collect_gitlink_paths(repo_root, &entries, cancel);
    if cancel.is_cancelled() {
        return Ok(None);
    }
    if !gitlinks.is_empty() {
        entries.retain(|e| {
            !gitlinks.contains(&e.rel_path)
                && e.orig_path
                    .as_ref()
                    .is_none_or(|orig| !gitlinks.contains(orig))
        });
    }
    Ok(Some(entries))
}

/// Identifies `160000` gitlink (submodule) paths among tracked status entries so
/// staged or deleted submodules are omitted consistently with `git diff --raw`.
fn collect_gitlink_paths(
    repo_root: &Path,
    entries: &[GitEntry],
    cancel: &LfsCancelToken,
) -> HashSet<PathBuf> {
    let mut candidates: Vec<&Path> = Vec::new();
    for entry in entries {
        if entry.kind != GitStatusKind::Untracked {
            candidates.push(entry.rel_path.as_path());
            if let Some(orig) = entry.orig_path.as_deref() {
                candidates.push(orig);
            }
        }
    }
    let mut gitlinks = HashSet::new();
    if candidates.is_empty() || cancel.is_cancelled() {
        return gitlinks;
    }

    // Query in bounded literal-pathspec batches so large dirty trees never exceed
    // OS argv limits and glob characters in filenames match only exact paths.
    let batches = chunk_paths_for_argv(&candidates);
    for chunk in &batches {
        if cancel.is_cancelled() {
            return gitlinks;
        }
        let mut ls_files = git_literal_command(repo_root);
        ls_files.args(["ls-files", "-z", "--stage", "--"]);
        for p in *chunk {
            ls_files.arg(p);
        }
        if let Ok(Some(out)) = run_cancellable_output(&mut ls_files, cancel) {
            if out.status.success() {
                collect_mode_160000_records(&out.stdout, &mut gitlinks);
            }
        }
    }

    // Also inspect `HEAD` so a submodule staged for deletion (`D  submod`) whose
    // index entry and working directory are already gone is still detected as `160000`.
    if !cancel.is_cancelled() && has_head_commit(repo_root) {
        for chunk in &batches {
            if cancel.is_cancelled() {
                return gitlinks;
            }
            let mut ls_tree = git_literal_command(repo_root);
            ls_tree.args(["ls-tree", "-z", "HEAD", "--"]);
            for p in *chunk {
                ls_tree.arg(p);
            }
            if let Ok(Some(out)) = run_cancellable_output(&mut ls_tree, cancel) {
                if out.status.success() {
                    collect_mode_160000_records(&out.stdout, &mut gitlinks);
                }
            }
        }
    }
    gitlinks
}

fn collect_mode_160000_records(raw: &[u8], out: &mut HashSet<PathBuf>) {
    for record in raw.split(|&b| b == 0) {
        if record.starts_with(b"160000 ") {
            if let Some(tab_pos) = record.iter().position(|&b| b == b'\t') {
                let path_bytes = &record[tab_pos + 1..];
                if !path_bytes.is_empty() {
                    out.insert(bytes_to_path_buf(path_bytes));
                }
            }
        }
    }
}

fn run_git_diff_raw(
    repo_root: &Path,
    work_dir: &Path,
    tree_prefix: &Path,
    raw_diff_args: &[OsString],
    no_rename_detection: bool,
    cancel: &LfsCancelToken,
) -> Result<Option<Vec<GitEntry>>, String> {
    validate_git_diff_args(raw_diff_args)?;

    // Pin `diff.relative=false` and place `--no-color`, `--no-ext-diff`, and
    // `--no-relative` before user args so bare pathspecs (without `--`) stay valid
    // while `diff.relative` / `diff.external` config is neutralized (`validate_git_diff_args`
    // already rejects `--relative` and `--ext-diff` in `raw_diff_args`).
    let mut cmd = git_command(work_dir);
    cmd.args([
        "-c",
        "diff.relative=false",
        "diff",
        "-z",
        "--raw",
        "--no-color",
        "--no-ext-diff",
        "--no-relative",
        "--ignore-submodules",
    ]);

    let has_git_no_renames = raw_diff_args
        .iter()
        .take_while(|a| *a != "--")
        .any(|a| a == "--no-renames");
    if no_rename_detection && !has_git_no_renames {
        cmd.arg("--no-renames");
    }

    let mut after_double_dash = false;
    for arg in raw_diff_args {
        if !after_double_dash {
            if arg == "--" {
                after_double_dash = true;
            } else if arg == "--no-rename-detection" {
                continue;
            }
        }
        cmd.arg(arg);
    }

    let Some(output) = run_cancellable_output(&mut cmd, cancel)
        .map_err(|err| format!("Failed to invoke git diff: {err}"))?
    else {
        return Ok(None);
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("git diff failed: {}", stderr.trim()));
    }
    parse_diff_raw_z_checked(repo_root, tree_prefix, &output.stdout).map(Some)
}

fn append_untracked_entries(
    repo_root: &Path,
    work_dir: &Path,
    tree_prefix: &Path,
    pathspecs: &[OsString],
    entries: &mut Vec<GitEntry>,
    cancel: &LfsCancelToken,
) -> Result<bool, String> {
    let existing: HashSet<PathBuf> = entries.iter().map(|e| e.rel_path.clone()).collect();
    // Without pathspecs, `git diff` scans the entire repository regardless of cwd,
    // so run `git ls-files` from `repo_root` to avoid missing untracked files outside `work_dir`.
    let ls_dir = if pathspecs.is_empty() {
        repo_root
    } else {
        work_dir
    };
    let Some(untracked) = list_untracked_files(ls_dir, pathspecs, cancel)? else {
        return Ok(false);
    };
    for (rel_path, is_dir_entry) in untracked {
        if existing.contains(&rel_path) {
            continue;
        }
        let tree_path = if tree_prefix.as_os_str().is_empty() {
            rel_path.clone()
        } else {
            tree_prefix.join(&rel_path)
        };
        entries.push(GitEntry {
            repo_root: repo_root.to_path_buf(),
            tree_path,
            rel_path,
            orig_path: None,
            status_code: "??".into(),
            similarity: None,
            kind: GitStatusKind::Untracked,
            left_present: false,
            right_present: !is_dir_entry,
            right_is_symlink: false,
        });
    }
    Ok(true)
}

fn list_untracked_files(
    work_dir: &Path,
    pathspecs: &[OsString],
    cancel: &LfsCancelToken,
) -> Result<Option<Vec<(PathBuf, bool)>>, String> {
    let mut cmd = git_command(work_dir);
    cmd.args(["ls-files", "-z", "--others", "--exclude-standard", "--full-name"]);
    if !pathspecs.is_empty() {
        cmd.arg("--");
        cmd.args(pathspecs);
    }
    let Some(output) = run_cancellable_output(&mut cmd, cancel)
        .map_err(|err| format!("Failed to invoke git ls-files: {err}"))?
    else {
        return Ok(None);
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("git ls-files failed: {}", stderr.trim()));
    }
    Ok(Some(
        output
            .stdout
            .split(|&b| b == 0)
            .filter(|part| !part.is_empty())
            .map(|part| {
                let is_dir_entry = part.ends_with(b"/");
                let trimmed = part.strip_suffix(b"/").unwrap_or(part);
                (bytes_to_path_buf(trimmed), is_dir_entry)
            })
            .collect(),
    ))
}

fn run_all_submodules_scan(
    toplevel: &Path,
    no_rename_detection: bool,
    cancel: &LfsCancelToken,
) -> Result<Option<Vec<GitEntry>>, String> {
    let mut all_entries = Vec::new();
    let mut repos: Vec<PathBuf> = vec![PathBuf::new()];
    repos.extend(get_submodule_paths(toplevel));

    let head_args = [OsString::from("HEAD")];
    for sub in repos {
        if cancel.is_cancelled() {
            return Ok(None);
        }
        let sub_abs = if sub.as_os_str().is_empty() {
            toplevel.to_path_buf()
        } else {
            toplevel.join(&sub)
        };
        let mut sub_entries = if has_head_commit(&sub_abs) {
            let Some(entries) =
                run_git_diff_raw(&sub_abs, &sub_abs, &sub, &head_args, no_rename_detection, cancel)?
            else {
                return Ok(None);
            };
            entries
        } else {
            Vec::new()
        };
        if !append_untracked_entries(&sub_abs, &sub_abs, &sub, &[], &mut sub_entries, cancel)? {
            return Ok(None);
        }
        all_entries.extend(sub_entries);
    }
    Ok(Some(all_entries))
}

pub(crate) fn get_submodule_paths(toplevel: &Path) -> Vec<PathBuf> {
    let gitmodules = toplevel.join(".gitmodules");
    if !gitmodules.exists() {
        return Vec::new();
    }
    // Use `-z` so submodule keys containing whitespace and non-UTF-8 paths parse unambiguously.
    let Ok(output) = git_command(toplevel)
        .arg("config")
        .arg("--file")
        .arg(&gitmodules)
        .args(["-z", "--get-regexp", r"^submodule\..*\.path$"])
        .output()
    else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    let mut subs = Vec::new();
    for record in output.stdout.split(|&b| b == 0) {
        if let Some(nl_pos) = record.iter().position(|&b| b == b'\n') {
            let value = &record[nl_pos + 1..];
            if value.is_empty() {
                continue;
            }
            let sub_path = bytes_to_path_buf(value);
            if toplevel.join(&sub_path).join(".git").exists() {
                subs.push(sub_path);
            }
        }
    }
    subs
}

pub(crate) fn has_head_commit(repo_dir: &Path) -> bool {
    git_command(repo_dir)
        .args(["rev-parse", "--verify", "--quiet", "HEAD"])
        .output()
        .is_ok_and(|o| o.status.success())
}

const GIT_BLOB_BINARY_PROBE_BYTES: usize = 8 * 1024;

pub enum GitBlobLoad {
    /// Complete blob bytes (no NUL byte found in the initial 8 KiB probe).
    Bytes(Vec<u8>),
    /// NUL byte detected in the initial 8 KiB probe; `git cat-file` was terminated
    /// early without buffering the rest of a potentially huge binary object.
    Binary,
    /// Path or index stage does not exist in Git.
    Missing,
}

/// Streams a Git blob via `git cat-file blob`, probing the first 8 KiB for NUL
/// bytes and terminating early on binary blobs instead of buffering them in RAM.
pub fn read_git_blob_probed(
    repo_root: &Path,
    spec: &OsStr,
    cancel: &LfsCancelToken,
) -> Result<GitBlobLoad, String> {
    if cancel.is_cancelled() {
        return Err("Cancelled reading Git blob.".into());
    }
    let mut cmd = git_command(repo_root);
    cmd.arg("cat-file")
        .arg("blob")
        .arg(spec)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_isolated_process_group(&mut cmd);
    let mut child = cmd
        .spawn()
        .map_err(|err| format!("Failed to invoke git cat-file: {err}"))?;
    if !cancel.register_pid(child.id()) {
        cancel.terminate_and_clear(&mut child);
        return Err("Cancelled reading Git blob.".into());
    }
    let Some(mut stdout_pipe) = child.stdout.take() else {
        cancel.terminate_and_clear(&mut child);
        return Err("git cat-file stdout pipe unavailable".to_owned());
    };
    let stderr_collector = child
        .stderr
        .take()
        .and_then(|stderr| spawn_stderr_collector(stderr, SUBPROCESS_STDERR_CAP));

    let mut probe = [0u8; GIT_BLOB_BINARY_PROBE_BYTES];
    let mut probe_len = 0usize;
    let mut hit_eof = false;
    while probe_len < probe.len() {
        match stdout_pipe.read(&mut probe[probe_len..]) {
            Ok(0) => {
                hit_eof = true;
                break;
            }
            Ok(n) => {
                probe_len += n;
                if probe[..probe_len].contains(&0) {
                    drop(stdout_pipe);
                    cancel.terminate_and_clear(&mut child);
                    return Ok(GitBlobLoad::Binary);
                }
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => {
                drop(stdout_pipe);
                cancel.terminate_and_clear(&mut child);
                if cancel.is_cancelled() {
                    return Err("Cancelled reading Git blob.".into());
                }
                return Err(format!("Failed to read git cat-file output: {err}"));
            }
        }
    }

    let mut bytes = Vec::with_capacity(probe_len);
    bytes.extend_from_slice(&probe[..probe_len]);
    if !hit_eof {
        if let Err(err) = stdout_pipe.read_to_end(&mut bytes) {
            drop(stdout_pipe);
            cancel.terminate_and_clear(&mut child);
            if cancel.is_cancelled() {
                return Err("Cancelled reading Git blob.".into());
            }
            return Err(format!("Failed to read git cat-file output: {err}"));
        }
    }
    drop(stdout_pipe);
    let status = match wait_cancellable_child(cancel, &mut child) {
        Ok(Some(status)) => status,
        Ok(None) => return Err("Cancelled reading Git blob.".into()),
        Err(err) => return Err(format!("Failed to wait for git cat-file: {err}")),
    };
    if status.success() {
        return Ok(GitBlobLoad::Bytes(bytes));
    }
    let stderr_bytes = finish_stderr(
        stderr_collector,
        SUBPROCESS_STDERR_CAP,
        SUBPROCESS_STDERR_DRAIN_WAIT,
    );
    let stderr = String::from_utf8_lossy(&stderr_bytes);
    let trimmed = stderr.trim();
    if is_missing_git_object(trimmed) || spec_targets_unborn_head(repo_root, spec) {
        return Ok(GitBlobLoad::Missing);
    }
    Err(format!(
        "git cat-file blob {} failed: {trimmed}",
        spec.to_string_lossy()
    ))
}

/// Reads the raw bytes of a Git blob specification (e.g. `HEAD:src/main.rs` or
/// `:2:src/main.rs`), returning `Ok(None)` when Git reports the path or index
/// stage is absent and `Err` for other failures.
#[cfg(test)]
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
    if is_missing_git_object(trimmed) || spec_targets_unborn_head(repo_root, spec) {
        return Ok(None);
    }
    Err(format!(
        "git cat-file blob {} failed: {trimmed}",
        spec.to_string_lossy()
    ))
}

fn spec_targets_unborn_head(repo_root: &Path, spec: &OsStr) -> bool {
    let starts_with_head = {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            spec.as_bytes().starts_with(b"HEAD:")
        }
        #[cfg(not(unix))]
        {
            spec.to_string_lossy().starts_with("HEAD:")
        }
    };
    starts_with_head && !has_head_commit(repo_root)
}

fn is_missing_git_object(stderr: &str) -> bool {
    stderr.contains("does not exist in")
        || stderr.contains("does not exist (neither on disk nor in the index)")
        || stderr.contains("exists on disk, but not in")
        || stderr.contains("is in the index, but not at stage")
}

/// Maximum byte length of a Git LFS pointer file (matches git-lfs's 1024-byte cutoff).
pub const MAX_LFS_POINTER_BYTES: usize = 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LfsPointer {
    /// 64 lowercase ASCII hex digits (SHA-256 digest).
    pub oid: String,
    /// Declared object byte size from the `size` field.
    pub size: u64,
}

impl LfsPointer {
    pub fn short_oid(&self) -> &str {
        match self.oid.char_indices().nth(12) {
            Some((end, _)) => &self.oid[..end],
            None => &self.oid,
        }
    }

    pub fn to_pointer_bytes(&self) -> Vec<u8> {
        format!(
            "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize {}\n",
            self.oid, self.size
        )
        .into_bytes()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LfsFetchError {
    Cancelled,
    Failed(String),
}

fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Parses a Git LFS v1 pointer payload, returning `None` for non-pointer files.
pub fn parse_lfs_pointer(bytes: &[u8]) -> Option<LfsPointer> {
    if bytes.is_empty() || bytes.len() > MAX_LFS_POINTER_BYTES {
        return None;
    }
    let text = std::str::from_utf8(bytes).ok()?;
    let trimmed = text.strip_suffix('\n').unwrap_or(text);
    let trimmed = trimmed.strip_suffix('\r').unwrap_or(trimmed);

    let mut lines = trimmed.split('\n');
    let first_raw = lines.next()?;
    let first = first_raw.strip_suffix('\r').unwrap_or(first_raw);
    if !matches!(
        first,
        "version https://git-lfs.github.com/spec/v1"
            | "version https://hawser.github.com/spec/v1"
            | "version http://git-lfs.github.com/spec/v1"
    ) {
        return None;
    }

    let mut oid: Option<String> = None;
    let mut size: Option<u64> = None;
    for raw_line in lines {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if line.is_empty() {
            return None;
        }
        let (key, value) = line.split_once(' ')?;
        if key.is_empty()
            || value.is_empty()
            || value.contains('\r')
            || !key
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-')
        {
            return None;
        }
        match key {
            "version" => return None,
            "oid" => {
                if oid.is_some() {
                    return None;
                }
                let hex = value.strip_prefix("sha256:")?;
                if !is_valid_sha256_hex(hex) {
                    return None;
                }
                oid = Some(hex.to_owned());
            }
            "size" => {
                if size.is_some() || !value.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                size = Some(value.parse::<u64>().ok()?);
            }
            _ => {}
        }
    }

    Some(LfsPointer {
        oid: oid?,
        size: size?,
    })
}

fn trim_trailing_newlines(mut raw: &[u8]) -> &[u8] {
    while let Some(&last) = raw.last() {
        if last == b'\n' || last == b'\r' {
            raw = &raw[..raw.len() - 1];
        } else {
            break;
        }
    }
    raw
}

fn git_common_dir(repo_root: &Path) -> Result<PathBuf, String> {
    let output = git_command(repo_root)
        .args(["rev-parse", "--git-common-dir"])
        .output()
        .map_err(|err| format!("Failed to invoke git rev-parse: {err}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("git rev-parse --git-common-dir failed: {}", stderr.trim()));
    }
    let raw = trim_trailing_newlines(&output.stdout);
    if raw.is_empty() {
        return Err("git rev-parse --git-common-dir returned an empty path.".into());
    }
    let path = bytes_to_path_buf(raw);
    if path.is_absolute() {
        Ok(path)
    } else {
        Ok(repo_root.join(path))
    }
}

/// Parses one line of `.git/objects/info/alternates`, supporting both raw paths
/// and Git's C-quoted path format (`"..."` with `\"`, `\\`, `\n`, `\t`, and octal escapes).
fn parse_git_alternate_line(line: &[u8]) -> Option<PathBuf> {
    if line.is_empty() || line.starts_with(b"#") {
        return None;
    }
    if !line.starts_with(b"\"") {
        return Some(bytes_to_path_buf(line));
    }
    if line.len() < 2 || !line.ends_with(b"\"") {
        return None;
    }
    let inner = &line[1..line.len() - 1];
    let mut out = Vec::with_capacity(inner.len());
    let mut i = 0usize;
    while i < inner.len() {
        if inner[i] != b'\\' {
            out.push(inner[i]);
            i += 1;
            continue;
        }
        i += 1;
        let esc = *inner.get(i)?;
        match esc {
            b'"' => {
                out.push(b'"');
                i += 1;
            }
            b'\\' => {
                out.push(b'\\');
                i += 1;
            }
            b'a' => {
                out.push(0x07);
                i += 1;
            }
            b'b' => {
                out.push(0x08);
                i += 1;
            }
            b'f' => {
                out.push(0x0c);
                i += 1;
            }
            b'n' => {
                out.push(b'\n');
                i += 1;
            }
            b'r' => {
                out.push(b'\r');
                i += 1;
            }
            b't' => {
                out.push(b'\t');
                i += 1;
            }
            b'v' => {
                out.push(0x0b);
                i += 1;
            }
            b'0'..=b'7' => {
                let d1 = inner.get(i + 1).copied()?;
                let d2 = inner.get(i + 2).copied()?;
                if !(b'0'..=b'7').contains(&d1) || !(b'0'..=b'7').contains(&d2) {
                    return None;
                }
                let val = ((esc - b'0') as u16) * 64
                    + ((d1 - b'0') as u16) * 8
                    + ((d2 - b'0') as u16);
                if val > 255 {
                    return None;
                }
                out.push(val as u8);
                i += 3;
            }
            _ => return None,
        }
    }
    Some(bytes_to_path_buf(&out))
}

fn lfs_storage_dirs(repo_root: &Path, common_dir: &Path) -> Vec<PathBuf> {
    // Query `lfs.storage` as a raw value (without `--path`) to match git-lfs, which
    // resolves relative paths against the common git dir without tilde expansion.
    let primary = git_command(repo_root)
        .args(["config", "--get", "lfs.storage"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| trim_trailing_newlines(&o.stdout).to_vec())
        .filter(|raw| !raw.is_empty())
        .map(|raw| {
            let configured = bytes_to_path_buf(&raw);
            if configured.is_absolute() {
                configured
            } else {
                common_dir.join(configured)
            }
        })
        .unwrap_or_else(|| common_dir.join("lfs"));

    let mut dirs = vec![primary];
    let objects_dir = common_dir.join("objects");
    if let Ok(raw_alts) = fs::read(objects_dir.join("info").join("alternates")) {
        for raw_line in raw_alts.split(|&b| b == b'\n') {
            let line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
            let Some(alt_path) = parse_git_alternate_line(line) else {
                continue;
            };
            let alt_objects = if alt_path.is_absolute() {
                alt_path
            } else {
                objects_dir.join(alt_path)
            };
            if alt_objects.file_name() == Some(OsStr::new("objects")) {
                if let Some(alt_git_dir) = alt_objects.parent() {
                    let alt_lfs = alt_git_dir.join("lfs");
                    if !dirs.contains(&alt_lfs) {
                        dirs.push(alt_lfs);
                    }
                }
            }
        }
    }
    dirs
}

/// Locates a Git LFS object in the repository's local LFS cache without
/// performing any network fetches.
pub fn find_local_lfs_object(
    repo_root: &Path,
    pointer: &LfsPointer,
) -> Result<Option<PathBuf>, String> {
    if !is_valid_sha256_hex(&pointer.oid) {
        return Ok(None);
    }
    let common_dir = git_common_dir(repo_root)?;
    let prefix1 = &pointer.oid[0..2];
    let prefix2 = &pointer.oid[2..4];
    for storage_dir in lfs_storage_dirs(repo_root, &common_dir) {
        let candidate = storage_dir
            .join("objects")
            .join(prefix1)
            .join(prefix2)
            .join(&pointer.oid);
        if fs::metadata(&candidate).is_ok_and(|meta| meta.file_type().is_file()) {
            return Ok(Some(candidate));
        }
    }
    Ok(None)
}

struct TrackedProcess {
    pid: u32,
    #[cfg(unix)]
    soft_signaled_at: Option<Instant>,
    terminated: bool,
    #[cfg(windows)]
    killer: Option<Child>,
}

fn remove_tracked_process(list: &mut Vec<TrackedProcess>, pid: u32) -> Option<TrackedProcess> {
    let pos = list.iter().position(|entry| entry.pid == pid)?;
    Some(list.swap_remove(pos))
}

/// Shared cancellation token for background Git subprocesses (Git LFS fetches
/// and Git Log Inject/Amend mutations).
///
/// Tracks active subprocess PIDs under a mutex shared with reaping so `cancel()`
/// can terminate each subprocess tree (including hooks and `git-lfs` grandchildren)
/// without risking signals to a reaped or reused PID.
#[derive(Default)]
pub struct LfsCancelToken {
    cancelled: AtomicBool,
    active_pids: Mutex<Vec<TrackedProcess>>,
}

impl LfsCancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        let mut guard = self.active_pids.lock().unwrap_or_else(|e| e.into_inner());
        for entry in guard.iter_mut() {
            if !entry.terminated {
                entry.terminated = true;
                #[cfg(windows)]
                {
                    entry.killer = spawn_terminate_process_tree(entry.pid);
                }
                #[cfg(not(windows))]
                {
                    terminate_process_tree(entry.pid);
                }
            }
        }
    }

    /// Signals active subprocess trees to shut down gracefully (`SIGTERM` on Unix so
    /// Git's signal handlers can clean up `.lock` files before exiting), allowing
    /// `terminate_gracefully_and_clear` on the worker thread to escalate to `SIGKILL`
    /// only if the process ignores `SIGTERM` past the grace timeout.
    pub fn cancel_graceful(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        let mut guard = self.active_pids.lock().unwrap_or_else(|e| e.into_inner());
        for entry in guard.iter_mut() {
            if !entry.terminated {
                #[cfg(unix)]
                {
                    if entry.soft_signaled_at.is_none() {
                        entry.soft_signaled_at = Some(Instant::now());
                        soft_terminate_process_tree(entry.pid);
                    }
                }
                #[cfg(windows)]
                {
                    entry.terminated = true;
                    entry.killer = spawn_terminate_process_tree(entry.pid);
                }
                #[cfg(not(any(unix, windows)))]
                {
                    entry.terminated = true;
                    terminate_process_tree(entry.pid);
                }
            }
        }
    }

    pub(crate) fn register_pid(&self, pid: u32) -> bool {
        let mut guard = self.active_pids.lock().unwrap_or_else(|e| e.into_inner());
        if self.cancelled.load(Ordering::SeqCst) {
            drop(guard);
            #[cfg(windows)]
            if let Some(mut killer) = spawn_terminate_process_tree(pid) {
                let _ = killer.wait();
            }
            #[cfg(not(windows))]
            terminate_process_tree(pid);
            return false;
        }
        guard.push(TrackedProcess {
            pid,
            #[cfg(unix)]
            soft_signaled_at: None,
            terminated: false,
            #[cfg(windows)]
            killer: None,
        });
        true
    }

    /// Registers `pid` for a mutating Git command; if cancellation was already
    /// requested, sends `SIGTERM` on Unix instead of immediate `SIGKILL` so the
    /// caller can wait cleanly via `terminate_gracefully_and_clear`.
    pub(crate) fn register_pid_graceful(&self, pid: u32) -> bool {
        let mut guard = self.active_pids.lock().unwrap_or_else(|e| e.into_inner());
        let already_cancelled = self.cancelled.load(Ordering::SeqCst);
        #[cfg(unix)]
        let soft_signaled_at = if already_cancelled {
            soft_terminate_process_tree(pid);
            Some(Instant::now())
        } else {
            None
        };
        guard.push(TrackedProcess {
            pid,
            #[cfg(unix)]
            soft_signaled_at,
            terminated: false,
            #[cfg(windows)]
            killer: None,
        });
        !already_cancelled
    }

    pub(crate) fn try_wait_and_clear(&self, child: &mut Child) -> io::Result<Option<ExitStatus>> {
        let pid = child.id();
        let mut guard = self.active_pids.lock().unwrap_or_else(|e| e.into_inner());
        #[cfg(unix)]
        if guard
            .iter()
            .any(|e| e.pid == pid && e.soft_signaled_at.is_some())
        {
            // Defer reaping to `terminate_gracefully_and_clear` so any surviving
            // grandchildren in `-pgid` receive the full grace-and-SIGKILL lifecycle.
            return Ok(None);
        }
        let res = child.try_wait()?;
        if res.is_some() {
            #[cfg(windows)]
            let killer = remove_tracked_process(&mut guard, pid).and_then(|e| e.killer);
            #[cfg(not(windows))]
            let _ = remove_tracked_process(&mut guard, pid);
            drop(guard);
            #[cfg(windows)]
            if let Some(mut killer) = killer {
                let _ = killer.wait();
            }
        }
        Ok(res)
    }

    pub(crate) fn terminate_and_clear(&self, child: &mut Child) {
        let pid = child.id();
        #[cfg(windows)]
        {
            let killer = {
                let mut guard = self.active_pids.lock().unwrap_or_else(|e| e.into_inner());
                match remove_tracked_process(&mut guard, pid) {
                    Some(entry) if entry.terminated => entry.killer,
                    _ => spawn_terminate_process_tree(pid),
                }
            };
            if let Some(mut killer) = killer {
                let _ = killer.wait();
            }
        }
        #[cfg(not(windows))]
        {
            let mut guard = self.active_pids.lock().unwrap_or_else(|e| e.into_inner());
            let already_terminated =
                remove_tracked_process(&mut guard, pid).is_some_and(|e| e.terminated);
            if !already_terminated {
                terminate_process_tree(pid);
            }
            drop(guard);
        }
        let _ = child.kill();
        let _ = child.wait();
    }

    /// Gives `child` and its isolated process group up to `grace` after `SIGTERM` to
    /// remove Git lockfiles and exit cleanly, polling both `child` and any remaining
    /// grandchildren in `-pgid` (`kill(-pgid, 0)`) and escalating to `SIGKILL` if any
    /// member of the process group is still alive after `grace`.
    pub(crate) fn terminate_gracefully_and_clear(&self, child: &mut Child, grace: Duration) {
        #[cfg(unix)]
        {
            let pid = child.id();
            let started = {
                let mut guard = self.active_pids.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(entry) = guard.iter_mut().find(|e| e.pid == pid) {
                    if entry.terminated {
                        None
                    } else {
                        Some(*entry.soft_signaled_at.get_or_insert_with(|| {
                            soft_terminate_process_tree(pid);
                            Instant::now()
                        }))
                    }
                } else {
                    None
                }
            };

            if let Some(started) = started {
                let mut child_reaped = false;
                loop {
                    {
                        let mut guard = self.active_pids.lock().unwrap_or_else(|e| e.into_inner());
                        if !child_reaped {
                            if let Ok(Some(_)) = child.try_wait() {
                                child_reaped = true;
                            }
                        }
                        // In POSIX kernels, a PGID/SID cannot be reused for a new process
                        // while any live member remains in that process group, so probing
                        // `-pgid` remains race-free even after `child` itself exits.
                        let group_alive = process_group_has_live_members(pid);
                        if child_reaped && !group_alive {
                            let _ = remove_tracked_process(&mut guard, pid);
                            return;
                        }
                        if started.elapsed() >= grace {
                            let already_hard = remove_tracked_process(&mut guard, pid)
                                .is_some_and(|e| e.terminated);
                            if !already_hard && group_alive {
                                terminate_process_tree(pid);
                            }
                            break;
                        }
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                if !child_reaped {
                    let _ = child.kill();
                    let _ = child.wait();
                }
                let reap_wait = Instant::now();
                while reap_wait.elapsed() < Duration::from_millis(250)
                    && process_group_has_live_members(pid)
                {
                    thread::sleep(Duration::from_millis(5));
                }
                return;
            }
        }
        #[cfg(not(unix))]
        let _ = grace;

        self.terminate_and_clear(child);
    }
}

#[cfg(unix)]
pub(crate) fn configure_isolated_process_group(cmd: &mut Command) {
    use std::os::unix::process::CommandExt;
    extern "C" {
        fn setsid() -> i32;
    }
    // SAFETY: `setsid()` is async-signal-safe. Running the child in its own session
    // both creates a dedicated process group (`pgid == pid`) for clean tree cancellation
    // and detaches `/dev/tty` so `ssh`, hooks, or credential helpers cannot freeze on
    // `SIGTTIN` / `SIGTTOU` when `contra` is launched from a terminal.
    unsafe {
        cmd.pre_exec(|| {
            if setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

#[cfg(not(unix))]
pub(crate) fn configure_isolated_process_group(_cmd: &mut Command) {}

#[cfg(unix)]
fn process_group_has_live_members(pid: u32) -> bool {
    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    let Ok(pgid) = i32::try_from(pid) else {
        return false;
    };
    if pgid <= 0 {
        return false;
    }
    // SAFETY: Signal `0` performs an existence check on `-pgid` without delivering a signal.
    let rc = unsafe { kill(-pgid, 0) };
    rc == 0 || io::Error::last_os_error().kind() == io::ErrorKind::PermissionDenied
}

#[cfg(unix)]
fn signal_process_tree(pid: u32, sig: i32) {
    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    if let Ok(pgid) = i32::try_from(pid) {
        if pgid > 0 {
            // SAFETY: The child was spawned in a dedicated session/process group via
            // `setsid()`, so `-pgid` targets only that child's process group while
            // `active_pids` is locked prior to reaping.
            unsafe {
                kill(-pgid, sig);
            }
        }
    }
}

#[cfg(unix)]
fn soft_terminate_process_tree(pid: u32) {
    const SIGTERM: i32 = 15;
    signal_process_tree(pid, SIGTERM);
}

#[cfg(unix)]
fn terminate_process_tree(pid: u32) {
    const SIGKILL: i32 = 9;
    signal_process_tree(pid, SIGKILL);
}

#[cfg(windows)]
fn spawn_terminate_process_tree(pid: u32) -> Option<Child> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    Command::new("taskkill")
        .args(["/F", "/T", "/PID", &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .ok()
}

#[cfg(not(any(unix, windows)))]
fn terminate_process_tree(_pid: u32) {}

fn trim_tail_to_cap(kept: &mut Vec<u8>, cap: usize) {
    if kept.len() <= cap {
        return;
    }
    let mut drop_n = kept.len() - cap;
    // Advance past a partial leading line when complete non-empty lines follow,
    // so summary parsing never mistakes a chopped progress line for an error.
    if kept[drop_n - 1] != b'\n' {
        if let Some(nl_offset) = kept[drop_n..].iter().position(|&b| b == b'\n') {
            let after_nl = drop_n + nl_offset + 1;
            if kept[after_nl..].iter().any(|b| !b.is_ascii_whitespace()) {
                drop_n = after_nl;
            }
        }
    }
    kept.drain(..drop_n);
}

fn append_tail_capped(kept: &mut Vec<u8>, data: &[u8], cap: usize) {
    kept.extend_from_slice(data);
    if kept.len() > cap.saturating_mul(2) {
        trim_tail_to_cap(kept, cap);
    }
}

struct SharedStderr {
    buf: Arc<Mutex<Vec<u8>>>,
    done_rx: Receiver<()>,
}

fn spawn_stderr_collector(
    mut stream: impl Read + Send + 'static,
    cap: usize,
) -> Option<SharedStderr> {
    let shared_buf = Arc::new(Mutex::new(Vec::new()));
    let worker_buf = Arc::clone(&shared_buf);
    let (done_tx, done_rx) = mpsc::channel();
    thread::Builder::new()
        .name("contra-lfs-stderr".into())
        .spawn(move || {
            let mut chunk = [0u8; 4096];
            loop {
                match stream.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => {
                        let mut kept = worker_buf.lock().unwrap_or_else(|e| e.into_inner());
                        append_tail_capped(&mut kept, &chunk[..n], cap);
                    }
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            let _ = done_tx.send(());
        })
        .ok()?;
    Some(SharedStderr {
        buf: shared_buf,
        done_rx,
    })
}

fn finish_stderr(collector: Option<SharedStderr>, cap: usize, wait_limit: Duration) -> Vec<u8> {
    let Some(collector) = collector else {
        return Vec::new();
    };
    // Wait briefly for normal EOF; if a lingering background daemon (such as an
    // `ssh ControlPersist` master) inherited the stderr pipe, return whatever was
    // captured instead of blocking the loader indefinitely.
    let _ = collector.done_rx.recv_timeout(wait_limit);
    let mut kept = collector.buf.lock().unwrap_or_else(|e| e.into_inner()).clone();
    trim_tail_to_cap(&mut kept, cap);
    kept
}

fn strip_verbose_smudge_prefix(line: &str) -> &str {
    // Strip git-lfs's redundant `<unknown file>` smudge wrapper so the underlying
    // SSH / HTTP / remote error is immediately visible in compact pane banners.
    const MARKER: &str = "Smudge error: Error downloading ";
    if let Some(idx) = line.find(MARKER) {
        let rest = &line[idx + MARKER.len()..];
        if let Some(close) = rest.find("): ") {
            let trimmed = rest[close + 3..].trim();
            if !trimmed.is_empty() {
                return trimmed;
            }
        }
    }
    line
}

fn summarize_lfs_fetch_stderr(stderr: &[u8], status: ExitStatus) -> String {
    let text = String::from_utf8_lossy(stderr);
    let mut first_non_empty: Option<&str> = None;
    for raw_line in text.lines() {
        // Keep the latest non-empty carriage-return segment so terminal progress updates
        // and trailing '\r' characters never hide the actual error message.
        let Some(line) = raw_line.rsplit('\r').map(str::trim).find(|s| !s.is_empty()) else {
            continue;
        };
        if first_non_empty.is_none() {
            first_non_empty = Some(line);
        }
        if !line.starts_with("Downloading ")
            && !line.starts_with("Errors logged to ")
            && !line.starts_with("Use `git lfs logs")
        {
            return strip_verbose_smudge_prefix(line).to_owned();
        }
    }
    first_non_empty
        .map(|l| strip_verbose_smudge_prefix(l).to_owned())
        .unwrap_or_else(|| format!("git lfs smudge exited with {status}"))
}

fn is_custom_ssh_variant(val: &str) -> bool {
    let trimmed = val.trim();
    !trimmed.is_empty()
        && !trimmed.eq_ignore_ascii_case("auto")
        && !trimmed.eq_ignore_ascii_case("ssh")
}

fn has_custom_ssh_in_config_z(stdout: &[u8]) -> bool {
    let mut last_ssh_command: Option<&[u8]> = None;
    let mut last_ssh_variant: Option<&[u8]> = None;
    for entry in stdout.split(|&b| b == 0) {
        if entry.is_empty() {
            continue;
        }
        let (key, val) = match entry.iter().position(|&b| b == b'\n') {
            Some(pos) => (&entry[..pos], &entry[pos + 1..]),
            None => (entry, &[][..]),
        };
        if key.eq_ignore_ascii_case(b"core.sshcommand") {
            last_ssh_command = Some(val);
        } else if key.eq_ignore_ascii_case(b"ssh.variant") {
            last_ssh_variant = Some(val);
        }
    }
    last_ssh_command.is_some_and(|v| v.iter().any(|b| !b.is_ascii_whitespace()))
        || last_ssh_variant.is_some_and(|v| is_custom_ssh_variant(&String::from_utf8_lossy(v)))
}

fn has_custom_ssh_command(repo_root: &Path) -> bool {
    if std::env::var_os("GIT_SSH_COMMAND").is_some_and(|v| !v.is_empty())
        || std::env::var_os("GIT_SSH").is_some_and(|v| !v.is_empty())
        || std::env::var_os("GIT_SSH_VARIANT")
            .is_some_and(|v| is_custom_ssh_variant(&v.to_string_lossy()))
    {
        return true;
    }
    git_command(repo_root)
        .args([
            "config",
            "-z",
            "--get-regexp",
            "^(core\\.sshcommand|ssh\\.variant)$",
        ])
        .output()
        .is_ok_and(|o| o.status.success() && has_custom_ssh_in_config_z(&o.stdout))
}

/// Fetches a single Git LFS object into the repository's local LFS cache via
/// `git lfs smudge`, discarding stdout so large objects are never buffered in
/// memory, failing fast on SSH/network errors, and terminating the entire
/// subprocess group promptly if `cancel` is signalled.
pub fn fetch_local_lfs_object(
    repo_root: &Path,
    pointer: &LfsPointer,
    cancel: &LfsCancelToken,
) -> Result<PathBuf, LfsFetchError> {
    const MAX_STDERR_BYTES: usize = 64 * 1024;
    const STDERR_DRAIN_WAIT: Duration = Duration::from_millis(250);
    if cancel.is_cancelled() {
        return Err(LfsFetchError::Cancelled);
    }
    if !is_valid_sha256_hex(&pointer.oid) {
        return Err(LfsFetchError::Failed("Invalid Git LFS object ID.".into()));
    }

    let mut cmd = git_command(repo_root);
    cmd.env_remove("GIT_LFS_SKIP_SMUDGE")
        .env_remove("GIT_LFS_SKIP_DOWNLOAD_ERRORS")
        .env("GIT_TERMINAL_PROMPT", "0")
        .args([
            "-c",
            "lfs.skipdownloaderrors=false",
            "-c",
            "lfs.fetchexclude=",
            "-c",
            "lfs.fetchinclude=",
            "-c",
            "lfs.ssh.retries=0",
            "-c",
            "lfs.ssh.automultiplex=false",
            "-c",
            "lfs.transfer.maxretries=1",
            "-c",
            "lfs.transfer.maxretrydelay=0",
            "-c",
            "lfs.transfer.maxRetryTime=10",
            "-c",
            "lfs.dialtimeout=10",
            "-c",
            "lfs.tlstimeout=10",
            "-c",
            "lfs.activitytimeout=30",
        ]);
    // Provide non-interactive OpenSSH timeouts and disable ControlPersist daemon
    // spawning when the user has not configured a custom SSH command or variant,
    // so unreachable hosts or interactive prompts fail promptly without leaking
    // background ssh masters holding stderr open.
    if !has_custom_ssh_command(repo_root) {
        cmd.args([
            "-c",
            "core.sshCommand=ssh -o BatchMode=yes -o ConnectTimeout=10 -o ServerAliveInterval=15 -o ServerAliveCountMax=2 -o ControlPersist=no",
        ]);
    }
    cmd.args(["lfs", "smudge"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    configure_isolated_process_group(&mut cmd);

    let mut child = cmd
        .spawn()
        .map_err(|err| LfsFetchError::Failed(format!("Failed to invoke git lfs smudge: {err}")))?;

    if !cancel.register_pid(child.id()) {
        let _ = child.kill();
        let _ = child.wait();
        return Err(LfsFetchError::Cancelled);
    }

    let stderr_collector = child
        .stderr
        .take()
        .and_then(|stderr| spawn_stderr_collector(stderr, MAX_STDERR_BYTES));

    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(&pointer.to_pointer_bytes());
    }

    let status = loop {
        if cancel.is_cancelled() {
            cancel.terminate_and_clear(&mut child);
            return Err(LfsFetchError::Cancelled);
        }
        match cancel.try_wait_and_clear(&mut child) {
            Ok(Some(status)) => break status,
            Ok(None) => thread::sleep(Duration::from_millis(25)),
            Err(err) => {
                cancel.terminate_and_clear(&mut child);
                return Err(LfsFetchError::Failed(format!(
                    "Failed while waiting for git lfs smudge: {err}"
                )));
            }
        }
    };

    if cancel.is_cancelled() {
        return Err(LfsFetchError::Cancelled);
    }

    if !status.success() {
        let stderr_bytes = finish_stderr(stderr_collector, MAX_STDERR_BYTES, STDERR_DRAIN_WAIT);
        return Err(LfsFetchError::Failed(summarize_lfs_fetch_stderr(
            &stderr_bytes,
            status,
        )));
    }
    match find_local_lfs_object(repo_root, pointer) {
        Ok(Some(path)) => Ok(path),
        Ok(None) => Err(LfsFetchError::Failed(
            "git lfs smudge completed, but the object was not found in the local LFS cache.".into(),
        )),
        Err(err) => Err(LfsFetchError::Failed(err)),
    }
}

/// Formats a byte count into a compact human-readable label for notices and tooltips.
pub fn format_byte_size(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if (bytes as f64) < MIB {
        format!("{:.1} KiB", bytes as f64 / KIB)
    } else if (bytes as f64) < GIB {
        format!("{:.1} MiB", bytes as f64 / MIB)
    } else {
        format!("{:.2} GiB", bytes as f64 / GIB)
    }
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

pub fn parse_porcelain_z(repo_root: &Path, raw: &[u8]) -> Vec<GitEntry> {
    let mut entries = Vec::new();
    let mut parts = raw.split(|&b| b == 0);
    while let Some(record) = parts.next() {
        if record.len() < 4 || record[2] != b' ' {
            continue;
        }
        let x = record[0] as char;
        let y = record[1] as char;
        let raw_path = &record[3..];
        let is_dir_entry = raw_path.ends_with(b"/");
        let trimmed_path = raw_path.strip_suffix(b"/").unwrap_or(raw_path);
        let rel_path = bytes_to_path_buf(trimmed_path);
        let orig_path = if matches!(x, 'R' | 'C') || matches!(y, 'R' | 'C') {
            parts.next().map(bytes_to_path_buf)
        } else {
            None
        };
        let kind = classify_codes(x, y);
        // `DU` (deleted by us) and `DD` (deleted by both) are absent from HEAD.
        let left_present = !matches!((x, y), ('?', '?') | ('A', _) | (_, 'A') | ('D', 'U') | ('D', 'D'));
        // In porcelain v1, `UD` means deleted by them / modified by us (file still exists
        // in the working tree), whereas `DU`, `DD`, `D `, and `*D` have no working-tree file.
        let missing_in_worktree = matches!(
            (x, y),
            ('D', ' ') | ('D', 'U') | ('D', 'D') | (' ', 'D') | ('M', 'D') | ('A', 'D') | ('R', 'D') | ('C', 'D')
        );
        // Skip directory entries (such as submodules or untracked nested git repositories),
        // but preserve deleted tracked files even if an untracked directory now occupies that path.
        // `symlink_metadata` avoids following tracked symlinks that happen to target a directory.
        if is_dir_entry
            || (!missing_in_worktree
                && fs::symlink_metadata(repo_root.join(&rel_path))
                    .is_ok_and(|m| m.file_type().is_dir()))
        {
            continue;
        }
        let right_present = !missing_in_worktree;
        entries.push(GitEntry {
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
        });
    }
    entries
}

#[cfg(test)]
pub fn parse_diff_raw_z(repo_root: &Path, tree_prefix: &Path, raw: &[u8]) -> Vec<GitEntry> {
    parse_diff_raw_z_checked(repo_root, tree_prefix, raw).unwrap_or_default()
}

fn parse_diff_raw_z_checked(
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
        let fields: Vec<&str> = rest.split_whitespace().collect();
        if fields.len() < 5 {
            return Err(format!(
                "Malformed git diff --raw header: '{}'",
                meta_str.trim()
            ));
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

#[cfg(test)]
mod tests {
    use super::*;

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

        let raw = b"DU deleted_by_us.txt\0DD deleted_by_both.txt\0UD deleted_by_them.txt\0";
        let entries = parse_porcelain_z(root, raw);
        assert_eq!(entries.len(), 3);
        assert!(!entries[0].left_present && !entries[0].right_present);
        assert!(!entries[1].left_present && !entries[1].right_present);
        assert!(entries[2].left_present && entries[2].right_present);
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
}
