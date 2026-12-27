use std::path::{Component, Path, PathBuf};
use std::sync::mpsc::Receiver;
use std::sync::Arc;

use crate::diff_view::{prefetch_file_load, PaneSource, PaneSpec, PrefetchedFileLoad};
use crate::dir_diff::{spawn_dir_scan_with_notifier, DirCompareOptions, DirScanHandle};
use crate::filters::CompiledFileFilters;
use crate::fonts::{spawn_startup_font_load, StartupFontEvent};
use crate::git_log::{spawn_git_log_stream, GitLogStreamHandle};
use crate::git_vcs::{
    find_repo_root, git_blob_spec, repo_relative_path, spawn_deferred_git_diff_scan,
    try_find_repo_root, GitDiffCliSpec, GitDiffRequest, GitEntry, GitScanHandle, GitSide,
    GitStatusKind,
};
#[cfg(test)]
use crate::git_vcs::spawn_git_scan_with_notifier;
use crate::markdown_view::{is_markdown_path, spawn_markdown_load, MarkdownLoadHandle};
use crate::normalize_path;
use crate::repo_top::find_android_repo_top;
#[cfg(test)]
use crate::repo_top::RepoScanHandle;
use crate::self_update::{start_startup_update_check, StartupUpdateCheck};
use crate::settings::Settings;

use super::BASE_WINDOW_TITLE;

#[derive(Clone, Debug)]
pub enum LaunchTarget {
    Empty,
    Files {
        paths: Vec<PathBuf>,
        labels: Vec<String>,
        output: Option<PathBuf>,
    },
    Dirs {
        left: PathBuf,
        right: PathBuf,
    },
    GitLog {
        repo_root: PathBuf,
        subdir: Option<PathBuf>,
    },
    RepoTop {
        repo_top: PathBuf,
    },
    #[cfg(test)]
    GitDiff(GitDiffRequest),
    GitDiffDeferred(GitDiffCliSpec),
    GitFile {
        repo_root: PathBuf,
        rel_path: PathBuf,
        abs_path: PathBuf,
        left_label: Option<String>,
        right_label: Option<String>,
    },
    Markdown {
        path: PathBuf,
    },
}

/// Background work started before `eframe::run_native()` so file loading,
/// directory/Git scanning, and Wayland DPI detection overlap with window and
/// OpenGL initialization.
pub struct StartupPrefetch {
    pub(super) notifier: crate::RepaintNotifier,
    pub(crate) dpi: crate::dpi::PrefetchedScale,
    pub(super) fonts: Option<Receiver<StartupFontEvent>>,
    pub(super) update_check: StartupUpdateCheck,
    pub(super) work: PrefetchedTargetWork,
}

pub(super) enum PrefetchedTargetWork {
    None,
    FileLoad {
        title: String,
        specs: Vec<PaneSpec>,
        load: Option<PrefetchedFileLoad>,
        fixed_window_title: bool,
    },
    DirScan {
        options: DirCompareOptions,
        handle: DirScanHandle,
    },
    GitScan {
        request: Box<GitDiffRequest>,
        pending_cli: Option<GitDiffCliSpec>,
        handle: GitScanHandle,
    },
    GitLog {
        repo_root: PathBuf,
        subdir: Option<PathBuf>,
        handle: GitLogStreamHandle,
    },
    #[cfg(test)]
    RepoTop {
        repo_top: PathBuf,
        handle: RepoScanHandle,
    },
    MarkdownLoad {
        path: PathBuf,
        handle: MarkdownLoadHandle,
    },
}

impl StartupPrefetch {
    #[cfg(test)]
    pub fn empty() -> Self {
        Self {
            notifier: crate::RepaintNotifier::new(),
            dpi: crate::dpi::PrefetchedScale::default(),
            fonts: None,
            update_check: StartupUpdateCheck::Disabled,
            work: PrefetchedTargetWork::None,
        }
    }

    pub fn start(target: &LaunchTarget, settings: &Settings, may_use_wayland: bool) -> Self {
        let notifier = crate::RepaintNotifier::new();
        let dpi = crate::dpi::spawn_wayland_scale_prefetch(may_use_wayland);
        let fonts = spawn_startup_font_load(
            notifier.clone(),
            [
                settings.font_family.clone(),
                settings.tree_font_family.clone(),
                settings.ui_font_family.clone(),
            ],
        );
        let update_check =
            start_startup_update_check(settings.check_for_updates, notifier.clone());
        let work = match target {
            LaunchTarget::Empty => PrefetchedTargetWork::None,
            LaunchTarget::Files {
                paths,
                labels,
                output,
            } => {
                let (title, specs) = build_file_pane_specs(paths, labels, output.as_ref());
                let load = prefetch_file_load(notifier.clone(), &specs);
                PrefetchedTargetWork::FileLoad {
                    title,
                    specs,
                    load,
                    fixed_window_title: false,
                }
            }
            LaunchTarget::GitFile {
                repo_root,
                rel_path,
                abs_path,
                left_label,
                right_label,
            } => {
                let (title, specs) = build_git_file_pane_specs(
                    repo_root,
                    rel_path,
                    abs_path,
                    left_label.as_deref(),
                    right_label.as_deref(),
                );
                let load = prefetch_file_load(notifier.clone(), &specs);
                PrefetchedTargetWork::FileLoad {
                    title,
                    specs,
                    load,
                    fixed_window_title: true,
                }
            }
            LaunchTarget::Dirs { left, right } => {
                let options = DirCompareOptions {
                    quick_stat: settings.dir_diff.quick_stat,
                    file_filters: Arc::new(CompiledFileFilters::compile(&settings.file_filters)),
                };
                let handle = spawn_dir_scan_with_notifier(
                    notifier.clone(),
                    left.clone(),
                    right.clone(),
                    options.clone(),
                );
                PrefetchedTargetWork::DirScan { options, handle }
            }
            LaunchTarget::GitLog { repo_root, subdir } => {
                let handle =
                    spawn_git_log_stream(notifier.clone(), repo_root.clone(), subdir.clone());
                PrefetchedTargetWork::GitLog {
                    repo_root: repo_root.clone(),
                    subdir: subdir.clone(),
                    handle,
                }
            }
            LaunchTarget::RepoTop { .. } => {
                // Start the multi-threaded repo workspace scan after `eframe::run_native()`
                // creates the window so Wayland/X11 and software-GL (`llvmpipe`) setup run
                // without CPU/I/O contention.
                PrefetchedTargetWork::None
            }
            #[cfg(test)]
            LaunchTarget::GitDiff(request) => {
                let handle = spawn_git_scan_with_notifier(notifier.clone(), request.clone());
                PrefetchedTargetWork::GitScan {
                    request: Box::new(request.clone()),
                    pending_cli: None,
                    handle,
                }
            }
            LaunchTarget::GitDiffDeferred(spec) => {
                let request = spec.placeholder_request();
                let handle = spawn_deferred_git_diff_scan(notifier.clone(), spec.clone());
                PrefetchedTargetWork::GitScan {
                    request: Box::new(request),
                    pending_cli: Some(spec.clone()),
                    handle,
                }
            }
            LaunchTarget::Markdown { path } => {
                let handle = spawn_markdown_load(notifier.clone(), path.clone());
                PrefetchedTargetWork::MarkdownLoad {
                    path: path.clone(),
                    handle,
                }
            }
        };
        Self {
            notifier,
            dpi,
            fonts,
            update_check,
            work,
        }
    }
}

impl LaunchTarget {
    pub fn markdown_for_file(path: PathBuf) -> Result<Self, String> {
        if path.as_os_str().is_empty() {
            return Err("Markdown file path must not be empty.".into());
        }
        if !path.exists() {
            return Err(format!("Path does not exist: {}", path.display()));
        }
        if path.is_dir() {
            return Err(format!(
                "Expected a Markdown file, got a directory: {}",
                path.display()
            ));
        }
        Ok(Self::Markdown { path })
    }

    pub fn from_cli(
        paths: Vec<PathBuf>,
        labels: Vec<String>,
        output: Option<PathBuf>,
    ) -> Result<Self, String> {
        let cwd = std::env::current_dir().ok();
        Self::from_cli_with_cwd(paths, labels, output, cwd.as_deref())
    }

    fn validate_existing_dir(dir: &Path) -> Result<(), String> {
        if dir.as_os_str().is_empty() {
            return Err("Repository path must not be empty.".into());
        }
        if !dir.exists() {
            return Err(format!("Path does not exist: {}", dir.display()));
        }
        if !dir.is_dir() {
            return Err(format!(
                "Expected a Git repository or Android repo directory: {}",
                dir.display()
            ));
        }
        Ok(())
    }

    /// Opens the Git commit log for an existing directory inside a Git repository,
    /// scoping commits to the directory when it is a subdirectory of the repo root.
    #[cfg(test)]
    pub(super) fn git_log_for_dir(dir: &Path) -> Result<Self, String> {
        Self::validate_existing_dir(dir)?;
        let repo_root = find_repo_root(dir)?;
        Ok(Self::git_log_target(repo_root, dir, true))
    }

    fn git_log_target(repo_root: PathBuf, dir: &Path, scope_subdir: bool) -> Self {
        let subdir = if scope_subdir {
            let canon_target = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
            repo_relative_path(&repo_root, &canon_target)
                .ok()
                .filter(|rel| !rel.as_os_str().is_empty() && rel != Path::new("."))
        } else {
            None
        };
        Self::GitLog { repo_root, subdir }
    }

    fn has_git_metadata_component(path: &Path) -> bool {
        path.components()
            .any(|c| matches!(c, Component::Normal(name) if name == ".git"))
    }

    /// Detects whether an existing directory targets a Git repository (`GitLog`)
    /// or an enclosing Android `repo` workspace (`RepoTop`). When both exist
    /// (such as a Git project inside an Android repo, or an Android repo nested
    /// inside an outer Git repo), prefers whichever root is closer (preferring
    /// `GitLog` when both live in the same directory).
    fn detect_git_or_repo_dir(dir: &Path, scope_git_subdir: bool) -> Option<Self> {
        if !dir.is_dir() {
            return None;
        }
        // Check both raw and canonicalized paths so relative paths inside `.git`
        // (e.g. `contra .` inside `.git/objects`) and symlinks into `.git` are
        // treated as outside any working tree.
        let canon_dir = dir.canonicalize().ok();
        if Self::has_git_metadata_component(dir)
            || canon_dir
                .as_deref()
                .is_some_and(Self::has_git_metadata_component)
        {
            return None;
        }
        let git_root = try_find_repo_root(dir);
        let repo_top = find_android_repo_top(dir).ok();
        match (git_root, repo_top) {
            (Some(git_root), Some(repo_top)) => {
                let canon_git = git_root.canonicalize().unwrap_or_else(|_| git_root.clone());
                let canon_repo = repo_top.canonicalize().unwrap_or_else(|_| repo_top.clone());
                if canon_repo != canon_git && canon_repo.starts_with(&canon_git) {
                    Some(Self::RepoTop { repo_top })
                } else {
                    Some(Self::git_log_target(git_root, dir, scope_git_subdir))
                }
            }
            (Some(git_root), None) => Some(Self::git_log_target(git_root, dir, scope_git_subdir)),
            (None, Some(repo_top)) => Some(Self::RepoTop { repo_top }),
            (None, None) => None,
        }
    }

    /// Opens the Git commit log (if `dir` is inside a Git repository) or the
    /// Android `repo` workspace overview (if `dir` is not a Git repository but
    /// has `.repo/` at or above it).
    pub(super) fn git_or_repo_for_dir(dir: &Path, scope_git_subdir: bool) -> Result<Self, String> {
        Self::validate_existing_dir(dir)?;
        if let Some(target) = Self::detect_git_or_repo_dir(dir, scope_git_subdir) {
            return Ok(target);
        }
        match find_repo_root(dir) {
            Ok(repo_root) => Ok(Self::git_log_target(repo_root, dir, scope_git_subdir)),
            Err(git_err) => Err(format!(
                "{git_err} (and no Android .repo directory found at or above {})",
                dir.display()
            )),
        }
    }

    pub(super) fn reject_file_diff_options(labels: &[String], output: Option<&PathBuf>) -> Result<(), String> {
        if !labels.is_empty() || output.is_some() {
            return Err("-L/--label and -o/--output require file comparison paths.".into());
        }
        Ok(())
    }

    pub(super) fn validate_file_diff_options(
        pane_count: usize,
        labels: &[String],
        output: Option<&PathBuf>,
    ) -> Result<(), String> {
        if labels.len() > pane_count {
            return Err(format!(
                "Too many -L/--label options ({} given for {pane_count} panes).",
                labels.len()
            ));
        }
        if let Some(out) = output {
            if out.as_os_str().is_empty() {
                return Err("Output path must not be empty.".into());
            }
            if out.is_dir() {
                return Err(format!("Output path is a directory: {}", out.display()));
            }
        }
        Ok(())
    }

    /// Resolves CLI paths into a `LaunchTarget`, using `cwd` to detect whether a
    /// zero-argument invocation should open the Git commit log, an Android `repo`
    /// workspace overview, or fall back to the empty launcher.
    pub fn from_cli_with_cwd(
        paths: Vec<PathBuf>,
        labels: Vec<String>,
        output: Option<PathBuf>,
        cwd: Option<&Path>,
    ) -> Result<Self, String> {
        if paths.iter().any(|p| p.as_os_str().is_empty()) {
            return Err("File and folder paths must not be empty.".into());
        }
        match paths.len() {
            0 => {
                Self::reject_file_diff_options(&labels, output.as_ref())?;
                if let Some(target) = cwd.and_then(|dir| Self::detect_git_or_repo_dir(dir, false))
                {
                    Ok(target)
                } else {
                    Ok(Self::Empty)
                }
            }
            1 => {
                let p = paths.into_iter().next().unwrap();
                if !p.exists() {
                    return Err(format!("Path does not exist: {}", p.display()));
                }
                if p.is_dir() {
                    Self::reject_file_diff_options(&labels, output.as_ref())?;
                    Self::git_or_repo_for_dir(&p, true)
                } else {
                    if output.is_some() {
                        return Err(
                            "-o/--output is only supported when comparing 2 or 3 files.".into(),
                        );
                    }
                    if labels.len() > 2 {
                        return Err(format!(
                            "Too many -L/--label options ({} given for 2 panes).",
                            labels.len()
                        ));
                    }
                    let mut label_iter = labels.into_iter();
                    let (left_label, right_label) = match (label_iter.next(), label_iter.next()) {
                        (None, None) => (None, None),
                        (Some(only), None) => (None, Some(only)),
                        (Some(left), Some(right)) => (Some(left), Some(right)),
                        (None, Some(_)) => unreachable!(),
                    };
                    match find_repo_root(&p) {
                        Ok(repo_root) => {
                            let rel_path = repo_relative_path(&repo_root, &p)?;
                            Ok(Self::GitFile {
                                repo_root,
                                rel_path,
                                abs_path: p,
                                left_label,
                                right_label,
                            })
                        }
                        Err(err) => {
                            if left_label.is_none()
                                && right_label.is_none()
                                && is_markdown_path(&p)
                            {
                                Ok(Self::Markdown { path: p })
                            } else {
                                Err(err)
                            }
                        }
                    }
                }
            }
            2 => {
                let a = &paths[0];
                let b = &paths[1];
                match (a.is_dir(), b.is_dir()) {
                    (true, true) => {
                        Self::reject_file_diff_options(&labels, output.as_ref())?;
                        Ok(Self::Dirs {
                            left: paths[0].clone(),
                            right: paths[1].clone(),
                        })
                    }
                    (false, false) => {
                        Self::validate_file_diff_options(2, &labels, output.as_ref())?;
                        Ok(Self::Files {
                            paths,
                            labels,
                            output,
                        })
                    }
                    _ => Err("Cannot compare a directory with a regular file.".into()),
                }
            }
            3 => {
                if paths.iter().any(|p| p.is_dir()) {
                    return Err("3-way comparison is supported for files only.".into());
                }
                Self::validate_file_diff_options(3, &labels, output.as_ref())?;
                Ok(Self::Files {
                    paths,
                    labels,
                    output,
                })
            }
            _ => Err("Expected 0 to 3 paths.".into()),
        }
    }

    pub fn window_title(&self) -> String {
        let cwd = std::env::current_dir().ok();
        let home = home_dir();
        self.window_title_with_env(cwd.as_deref(), home.as_deref())
    }

    pub(super) fn window_title_with_env(&self, cwd: Option<&Path>, home: Option<&Path>) -> String {
        let dir = match self {
            Self::Empty => None,
            Self::Files { paths, .. } => common_parent_of_files(paths, cwd),
            Self::Dirs { left, right } => {
                let norm = [normalize_path(left, cwd), normalize_path(right, cwd)];
                common_parent_of_dirs(&norm)
            }
            Self::GitLog {
                repo_root: root, ..
            }
            | Self::GitFile {
                repo_root: root, ..
            }
            | Self::RepoTop { repo_top: root } => Some(normalize_path(root, cwd)),
            #[cfg(test)]
            Self::GitDiff(req) => Some(normalize_path(&req.repo_root, cwd)),
            Self::GitDiffDeferred(spec) => Some(normalize_path(&spec.initial_repo_root(), cwd)),
            Self::Markdown { path } => common_parent_of_files(std::slice::from_ref(path), cwd),
        };
        format_window_title(dir.as_deref(), home)
    }
}

fn build_git_pane_spec(
    side: &GitSide,
    repo_root: &std::path::Path,
    path_in_side: &std::path::Path,
    present: bool,
    syntax_hint: &std::path::Path,
    worktree_match: Option<PathBuf>,
) -> PaneSpec {
    match side {
        GitSide::Worktree => {
            let abs_work = repo_root.join(path_in_side);
            let (source, reload_source) = match std::fs::metadata(&abs_work) {
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => (
                    PaneSource::Empty {
                        notice: Some("Deleted in working tree.".into()),
                        read_only: false,
                    },
                    Some(PaneSource::File(abs_work.clone())),
                ),
                _ => (PaneSource::File(abs_work.clone()), None),
            };
            PaneSpec {
                label: path_in_side.display().to_string(),
                path: Some(abs_work.clone()),
                save_path: Some(abs_work),
                source,
                reload_source,
            }
        }
        GitSide::Tree { .. } | GitSide::Index => {
            let side_label = side.label();
            let prefix = side.blob_prefix().unwrap_or_default();
            let path_display = path_in_side.display();
            let missing_notice = format!("File does not exist in {side_label}.");
            let blob_source = PaneSource::GitBlob {
                repo_root: repo_root.to_path_buf(),
                spec: git_blob_spec(&prefix, path_in_side),
                syntax_hint: syntax_hint.to_path_buf(),
                missing_notice: missing_notice.clone(),
                worktree_match,
            };
            let (source, reload_source) = if present {
                (blob_source, None)
            } else {
                (
                    PaneSource::Empty {
                        notice: Some(missing_notice),
                        read_only: true,
                    },
                    Some(blob_source),
                )
            };
            PaneSpec {
                label: format!("{side_label}:{path_display}"),
                path: None,
                save_path: None,
                source,
                reload_source,
            }
        }
    }
}

pub(super) fn build_file_pane_specs(
    paths: &[PathBuf],
    labels: &[String],
    output: Option<&PathBuf>,
) -> (String, Vec<PaneSpec>) {
    let count = paths.len();
    let mut specs = Vec::with_capacity(count);
    let mut names = Vec::with_capacity(count);
    for (i, path) in paths.iter().enumerate() {
        let label = labels
            .get(i)
            .cloned()
            .unwrap_or_else(|| crate::path_display_name(path));
        names.push(label.clone());
        let save_path = if count == 3 && i == 1 {
            output.cloned().or_else(|| Some(path.clone()))
        } else if count == 2 && i == 1 && output.is_some() {
            output.cloned()
        } else {
            Some(path.clone())
        };
        let (source, reload_source) = match std::fs::metadata(path) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => (
                PaneSource::Empty {
                    notice: Some(format!("New file (does not exist yet): {}", path.display())),
                    read_only: false,
                },
                Some(PaneSource::File(path.clone())),
            ),
            _ => (PaneSource::File(path.clone()), None),
        };
        specs.push(PaneSpec {
            label,
            path: Some(path.clone()),
            save_path,
            source,
            reload_source,
        });
    }
    (names.join(" | "), specs)
}

pub(super) fn build_git_file_pane_specs(
    repo_root: &Path,
    rel_path: &Path,
    abs_path: &Path,
    left_label: Option<&str>,
    right_label: Option<&str>,
) -> (String, Vec<PaneSpec>) {
    let rel_display = rel_path.display().to_string();
    let left_label = left_label
        .map(str::to_owned)
        .unwrap_or_else(|| format!("HEAD:{rel_display}"));
    let right_label = right_label
        .map(str::to_owned)
        .unwrap_or_else(|| rel_display.clone());
    let specs = vec![
        PaneSpec {
            label: left_label,
            path: None,
            save_path: None,
            source: PaneSource::GitBlob {
                repo_root: repo_root.to_path_buf(),
                spec: git_blob_spec("HEAD:", rel_path),
                syntax_hint: abs_path.to_path_buf(),
                missing_notice: "File does not exist in HEAD.".into(),
                worktree_match: None,
            },
            reload_source: None,
        },
        PaneSpec {
            label: right_label,
            path: Some(abs_path.to_path_buf()),
            save_path: Some(abs_path.to_path_buf()),
            source: PaneSource::File(abs_path.to_path_buf()),
            reload_source: None,
        },
    ];
    (format!("HEAD <> {rel_display}"), specs)
}

pub(super) fn git_entry_specs(left: &GitSide, right: &GitSide, entry: &GitEntry) -> Vec<PaneSpec> {
    let abs_work = entry.abs_worktree_path();
    if entry.kind == GitStatusKind::Conflicted && right.is_worktree() {
        let rel = &entry.rel_path;
        let rel_display = rel.display();
        let mut merged = build_git_pane_spec(
            right,
            &entry.repo_root,
            rel,
            entry.right_present,
            &abs_work,
            None,
        );
        merged.label = format!("MERGED ({rel_display})");
        return vec![
            PaneSpec {
                label: format!("OURS (:2:{rel_display})"),
                path: None,
                save_path: None,
                source: PaneSource::GitBlob {
                    repo_root: entry.repo_root.clone(),
                    spec: git_blob_spec(":2:", rel),
                    syntax_hint: abs_work.clone(),
                    missing_notice: "No 'ours' stage (:2:) blob.".into(),
                    worktree_match: None,
                },
                reload_source: None,
            },
            merged,
            PaneSpec {
                label: format!("THEIRS (:3:{rel_display})"),
                path: None,
                save_path: None,
                source: PaneSource::GitBlob {
                    repo_root: entry.repo_root.clone(),
                    spec: git_blob_spec(":3:", rel),
                    syntax_hint: abs_work,
                    missing_notice: "No 'theirs' stage (:3:) blob.".into(),
                    worktree_match: None,
                },
                reload_source: None,
            },
        ];
    }

    let left_hint = entry.repo_root.join(entry.left_path());
    let left_spec = build_git_pane_spec(
        left,
        &entry.repo_root,
        entry.left_path(),
        entry.left_present,
        &left_hint,
        None,
    );
    let right_worktree_match =
        (!right.is_worktree() && entry.right_present && !entry.right_is_symlink)
            .then(|| abs_work.clone());
    let right_spec = build_git_pane_spec(
        right,
        &entry.repo_root,
        &entry.rel_path,
        entry.right_present,
        &abs_work,
        right_worktree_match,
    );
    vec![left_spec, right_spec]
}

pub(super) fn home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("USERPROFILE")
            .or_else(|| std::env::var_os("HOME"))
            .map(PathBuf::from)
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("HOME").map(PathBuf::from)
    }
}

fn common_parent_of_dirs(dirs: &[PathBuf]) -> Option<PathBuf> {
    fn components_of(p: &Path) -> Vec<Component<'_>> {
        p.components()
            .filter(|c| !matches!(c, Component::CurDir))
            .collect()
    }
    let mut iter = dirs.iter();
    let first = iter.next()?;
    let mut prefix = components_of(first);
    let mut all_relative_non_parent =
        !matches!(prefix.first(), Some(Component::RootDir | Component::Prefix(_) | Component::ParentDir));
    for dir in iter {
        let comps = components_of(dir);
        if matches!(
            comps.first(),
            Some(Component::RootDir | Component::Prefix(_) | Component::ParentDir)
        ) {
            all_relative_non_parent = false;
        }
        let common_len = prefix
            .iter()
            .zip(comps.iter())
            .take_while(|(a, b)| **a == **b)
            .count();
        prefix.truncate(common_len);
        if prefix.is_empty() && !all_relative_non_parent {
            return None;
        }
    }
    if prefix.is_empty() {
        all_relative_non_parent.then(|| PathBuf::from("."))
    } else {
        Some(prefix.iter().collect())
    }
}

fn common_parent_of_files(paths: &[PathBuf], cwd: Option<&Path>) -> Option<PathBuf> {
    let parents: Vec<PathBuf> = paths
        .iter()
        .map(|p| {
            let norm = normalize_path(p, cwd);
            let parent = norm.parent().unwrap_or(&norm);
            if parent.as_os_str().is_empty() {
                PathBuf::from(".")
            } else {
                parent.to_path_buf()
            }
        })
        .collect();
    common_parent_of_dirs(&parents)
}

pub(super) fn abbreviate_home_path(dir: &Path, home: Option<&Path>) -> String {
    if let Some(home) = home.filter(|h| h.is_absolute()) {
        let norm_home = normalize_path(home, None);
        if norm_home.parent().is_some() {
            if let Ok(rel) = dir.strip_prefix(&norm_home) {
                return if rel.as_os_str().is_empty() {
                    "~".into()
                } else {
                    Path::new("~").join(rel).display().to_string()
                };
            }
        }
    }
    dir.display().to_string()
}

pub(super) fn format_window_title(dir: Option<&Path>, home: Option<&Path>) -> String {
    let Some(dir) = dir else {
        return BASE_WINDOW_TITLE.into();
    };
    let display = abbreviate_home_path(dir, home);
    format!("{BASE_WINDOW_TITLE} [{display}]")
}

pub(super) fn window_title_for_dir(dir: &Path) -> String {
    let cwd = std::env::current_dir().ok();
    let home = home_dir();
    let norm = normalize_path(dir, cwd.as_deref());
    format_window_title(Some(&norm), home.as_deref())
}

pub(super) fn window_title_for_files(paths: &[PathBuf]) -> String {
    let cwd = std::env::current_dir().ok();
    let home = home_dir();
    let dir = common_parent_of_files(paths, cwd.as_deref());
    format_window_title(dir.as_deref(), home.as_deref())
}

