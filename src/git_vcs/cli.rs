use std::borrow::Cow;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use super::{find_repo_root, git_command, EMPTY_TREE_SHA};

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
pub(super) fn validate_git_diff_args(args: &[OsString]) -> Result<(), String> {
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
                    | "--line-prefix"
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
                || s.starts_with("--line-prefix=")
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
                    | "--remerge-diff"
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
    /// Working-tree `git status --porcelain=v2 -z -uall` (`contra <repo>`).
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
            let parsed = parse_git_diff_args_with_cancel(&repo_root, &raw_diff_args, None)?;
            let _ = resolve_diff_sides_with_cancel(
                &repo_root,
                &parsed.revisions,
                parsed.extra_revision.as_deref(),
                parsed.is_cached,
                None,
            )?;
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
        Self::from_diff_cli_with_cancel(
            work_dir,
            raw_args,
            include_untracked,
            all_submodules,
            no_rename_detection,
            None,
        )
    }

    pub(crate) fn from_diff_cli_with_cancel(
        work_dir: PathBuf,
        raw_args: Vec<OsString>,
        include_untracked: bool,
        all_submodules: bool,
        no_rename_detection: bool,
        cancel: Option<&super::LfsCancelToken>,
    ) -> Result<Self, String> {
        if cancel.is_some_and(super::LfsCancelToken::is_cancelled) {
            return Err("Cancelled.".into());
        }
        validate_git_diff_args(&raw_args)?;
        let repo_root = find_repo_root(&work_dir)?;
        let parsed = parse_git_diff_args_with_cancel(&repo_root, &raw_args, cancel)?;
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

        let (left, right) = resolve_diff_sides_with_cancel(
            &repo_root,
            &parsed.revisions,
            parsed.extra_revision.as_deref(),
            parsed.is_cached,
            cancel,
        )?;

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
fn step_git_diff_option(args: &[OsString], i: usize) -> Option<(Cow<'_, str>, usize)> {
    let lossy = args.get(i)?.to_string_lossy();
    let s = lossy.as_ref();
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
    Some((lossy, i + advance))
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
            if matches!(s.as_ref(), "--cached" | "--staged") {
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
pub(super) struct ParsedDiffArgs {
    pub(super) revisions: Vec<String>,
    extra_revision: Option<String>,
    pathspecs: Vec<OsString>,
    is_cached: bool,
    no_renames: bool,
}

#[cfg(test)]
pub(super) fn parse_git_diff_args(repo_root: &Path, args: &[OsString]) -> ParsedDiffArgs {
    parse_git_diff_args_with_cancel(repo_root, args, None).unwrap_or_default()
}

fn parse_git_diff_args_with_cancel(
    repo_root: &Path,
    args: &[OsString],
    cancel: Option<&super::LfsCancelToken>,
) -> Result<ParsedDiffArgs, String> {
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
            if matches!(s.as_ref(), "--cached" | "--staged") {
                out.is_cached = true;
            } else if matches!(s.as_ref(), "--no-renames" | "--no-rename-detection") {
                out.no_renames = true;
            }
            i = next_i;
            continue;
        }
        if let Some(s) = arg.to_str() {
            let has_range = out.revisions.iter().any(|r| r.contains(".."));
            if out.revisions.len() < 2
                && !has_range
                && is_valid_rev_or_range(repo_root, s, cancel)?
            {
                out.revisions.push(s.to_owned());
                i += 1;
                continue;
            }
            if (out.revisions.len() >= 2 || has_range)
                && out.extra_revision.is_none()
                && is_valid_commit_or_range(repo_root, s, cancel)?
            {
                out.extra_revision = Some(s.to_owned());
                i += 1;
                continue;
            }
        }
        in_paths = true;
        out.pathspecs.push(arg.clone());
        i += 1;
    }
    Ok(out)
}

fn run_git_rev_parse_quiet(
    repo_root: &Path,
    spec: &str,
    cancel: Option<&super::LfsCancelToken>,
) -> Result<bool, String> {
    let mut cmd = git_command(repo_root);
    cmd.args(["rev-parse", "--verify", "--quiet", spec]);
    let output = match cancel {
        Some(token) => match super::run_cancellable_output(&mut cmd, token) {
            Ok(Some(o)) => o,
            Ok(None) => return Err("Cancelled.".into()),
            Err(_) => return Ok(false),
        },
        None => match cmd.output() {
            Ok(o) => o,
            Err(_) => return Ok(false),
        },
    };
    Ok(output.status.success())
}

fn is_valid_rev(
    repo_root: &Path,
    rev: &str,
    cancel: Option<&super::LfsCancelToken>,
) -> Result<bool, String> {
    if rev.is_empty() {
        return Ok(true);
    }
    if rev.starts_with('-') {
        return Ok(false);
    }
    run_git_rev_parse_quiet(repo_root, rev, cancel)
}

fn is_valid_commit(
    repo_root: &Path,
    rev: &str,
    cancel: Option<&super::LfsCancelToken>,
) -> Result<bool, String> {
    if rev.is_empty() {
        return Ok(true);
    }
    if rev.starts_with('-') {
        return Ok(false);
    }
    let spec = format!("{rev}^{{commit}}");
    run_git_rev_parse_quiet(repo_root, &spec, cancel)
}

fn matches_rev_or_range(
    arg: &str,
    check: impl Fn(&str) -> Result<bool, String>,
) -> Result<bool, String> {
    if arg.is_empty() {
        return Ok(false);
    }
    if let Some((left, right)) = arg.split_once("...").or_else(|| arg.split_once("..")) {
        if left.is_empty() && right.is_empty() {
            return Ok(false);
        }
        Ok(check(left)? && check(right)?)
    } else {
        check(arg)
    }
}

fn is_valid_rev_or_range(
    repo_root: &Path,
    arg: &str,
    cancel: Option<&super::LfsCancelToken>,
) -> Result<bool, String> {
    matches_rev_or_range(arg, |rev| is_valid_rev(repo_root, rev, cancel))
}

fn is_valid_commit_or_range(
    repo_root: &Path,
    arg: &str,
    cancel: Option<&super::LfsCancelToken>,
) -> Result<bool, String> {
    matches_rev_or_range(arg, |rev| is_valid_commit(repo_root, rev, cancel))
}

fn resolve_diff_sides_with_cancel(
    repo_root: &Path,
    revisions: &[String],
    extra_revision: Option<&str>,
    is_cached: bool,
    cancel: Option<&super::LfsCancelToken>,
) -> Result<(GitSide, GitSide), String> {
    if let Some(extra) = extra_revision {
        return Err(format!(
            "At most two revisions are supported (unexpected revision '{extra}'; pass '-- {extra}' if it is a path)."
        ));
    }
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
                let base = run_merge_base(repo_root, left_ref, right_ref, cancel)?;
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

fn run_merge_base(
    repo_root: &Path,
    left: &str,
    right: &str,
    cancel: Option<&super::LfsCancelToken>,
) -> Result<String, String> {
    let mut cmd = git_command(repo_root);
    cmd.args(["merge-base", left, right]);
    let output = match cancel {
        Some(token) => match super::run_cancellable_output(&mut cmd, token) {
            Ok(Some(o)) => o,
            Ok(None) => return Err("Cancelled.".into()),
            Err(err) => return Err(format!("Failed to run git merge-base: {err}")),
        },
        None => cmd
            .output()
            .map_err(|err| format!("Failed to run git merge-base: {err}"))?,
    };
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

