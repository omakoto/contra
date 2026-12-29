use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::git_vcs::{
    bytes_to_path_buf, configure_fast_process_group, configure_isolated_process_group,
    finish_stderr, get_submodule_paths_with_cancel, git_command, git_literal_command,
    has_head_commit_with_cancel, spawn_stderr_collector, GitDiffMode, GitDiffRequest, GitSide,
    LfsCancelToken, EMPTY_TREE_SHA, SHORT_HASH_ABBREV_ARG, SUBPROCESS_STDERR_CAP,
    SUBPROCESS_STDERR_DRAIN_WAIT,
};

pub const DEFAULT_MAX_COMMITS: usize = 5000;
const MAX_SUBDIR_EDITABILITY_COMMITS: usize = 50_000;
const FIRST_STREAM_BATCH: usize = 64;
const STREAM_BATCH_SIZE: usize = 128;
const STREAM_FLUSH_INTERVAL: Duration = Duration::from_millis(50);

const LOCAL_BRANCHES_LOG_FORMAT: &str =
    "--format=%m%x1f%S%x1f%P%x1f%H%x1f%h%x1f%ad%x1f%aE%x1f%D%x1f%s";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GitLogMode {
    #[default]
    Standard,
    LocalBranches,
    Graph,
}

impl GitLogMode {
    /// Returns `true` for modes that surface commits across all local branches
    /// rather than only `HEAD` (affecting unborn-HEAD loading and editability).
    pub const fn shows_all_local_branches(self) -> bool {
        matches!(self, Self::LocalBranches | Self::Graph)
    }
}

/// Pre-styled ANSI fragments emitted by `git log --graph` for a commit line.
/// Stores only git's graph prefix and `%C(auto)%d` ref decorations so all other
/// fields (hash, timestamp, author email, subject) render directly as literal
/// spans without duplicating data or risking ANSI injection from untrusted text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitLogGraphDisplay {
    pub graph_prefix: String,
    pub styled_decorations: String,
}

/// Classification of a ref decoration parsed from `git log` `%D`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GitLogBranchKind {
    Local,
    Remote,
    Other,
}

/// A branch or non-tag decoration parsed from `git log` `%D` (with
/// `--decorate=full`, or with `--decorate=short` followed by caller-side
/// classification against local `refs/heads/`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitLogBranch {
    pub name: String,
    pub kind: GitLogBranchKind,
}

impl GitLogBranch {
    pub const fn is_remote(&self) -> bool {
        matches!(self.kind, GitLogBranchKind::Remote)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitLogCommit {
    pub full_hash: String,
    pub short_hash: String,
    pub date: String,
    pub author_email: String,
    pub branches: Vec<GitLogBranch>,
    pub is_upstream_base: bool,
    pub subject: String,
    pub graph_display: Option<Box<GitLogGraphDisplay>>,
    /// Zero-based occurrence counter for commits repeated across multiple
    /// branch groups (e.g. a shared remote base in `LocalBranches` mode) so
    /// selection keys and egui widget IDs remain unique per displayed row.
    pub occurrence: usize,
}

impl GitLogCommit {
    /// Returns branch names pointing directly at this commit for clipboard
    /// copy, excluding non-branch decorations (`HEAD`, `grafted`, `refs/stash`,
    /// pseudorefs) and remote `*/HEAD` symrefs. Prefers local branches when
    /// any are present so tracked remote refs do not crowd them; otherwise
    /// returns remote-tracking branches.
    pub fn copyable_branch_names(&self) -> Vec<&str> {
        let local: Vec<&str> = self
            .branches
            .iter()
            .filter(|b| b.kind == GitLogBranchKind::Local)
            .map(|b| b.name.as_str())
            .collect();
        if !local.is_empty() {
            return local;
        }
        self.branches
            .iter()
            .filter(|b| b.kind == GitLogBranchKind::Remote && !b.name.ends_with("/HEAD"))
            .map(|b| b.name.as_str())
            .collect()
    }
}

/// A single output line from `git log --graph`: either a commit entry or a
/// graph-only connector line (`|\`, `|/`, `| |`, etc.).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GitLogGraphLine {
    Commit(GitLogCommit),
    Connector(String),
}

/// A single row entry emitted in `GitLogMode::LocalBranches`: either a commit
/// (an unpushed local commit or its nearest remote boundary) or a blank
/// separator dividing distinct branch groups.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GitLogLocalBranchesItem {
    Commit(GitLogCommit),
    Separator,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubmoduleInfo {
    pub rel_path: PathBuf,
    pub abs_path: PathBuf,
    pub dirty: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GitLogRow {
    AndroidRepo(PathBuf),
    AllSubmodules,
    LocalChanges,
    ParentRepo(PathBuf),
    DirtySubmodule(SubmoduleInfo),
    SubmodulesMenu,
    Commit(Box<GitLogCommit>),
    GraphConnector {
        line_index: usize,
        ansi_text: String,
    },
    Separator {
        line_index: usize,
    },
}

/// Identifies a row that can participate in single- or two-item diff selection
/// (commits and `[Local changes]`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DiffTarget {
    LocalChanges,
    Commit {
        full_hash: String,
        short_hash: String,
    },
}

impl DiffTarget {
    pub fn short_label(&self) -> &str {
        match self {
            Self::LocalChanges => "[Local changes]",
            Self::Commit { short_hash, .. } => short_hash,
        }
    }
}

impl GitLogRow {
    /// Returns `false` for non-interactive graph connector and separator rows so
    /// keyboard and pointer selection always stays on actionable entries.
    pub fn is_selectable(&self) -> bool {
        !matches!(self, Self::GraphConnector { .. } | Self::Separator { .. })
    }

    pub fn diff_target(&self) -> Option<DiffTarget> {
        match self {
            Self::LocalChanges => Some(DiffTarget::LocalChanges),
            Self::Commit(c) => Some(DiffTarget::Commit {
                full_hash: c.full_hash.clone(),
                short_hash: c.short_hash.clone(),
            }),
            _ => None,
        }
    }

    /// Stable key used to preserve selection across log refreshes.
    pub fn stable_key(&self) -> String {
        match self {
            Self::AndroidRepo(p) => format!("android_repo:{}", p.display()),
            Self::AllSubmodules => "all_submodules".into(),
            Self::LocalChanges => "local_changes".into(),
            Self::ParentRepo(p) => format!("parent:{}", p.display()),
            Self::DirtySubmodule(s) => format!("dirty_sub:{}", s.rel_path.display()),
            Self::SubmodulesMenu => "submodules_menu".into(),
            Self::Commit(c) => {
                if c.occurrence == 0 {
                    format!("commit:{}", c.full_hash)
                } else {
                    format!("commit:{}#{}", c.full_hash, c.occurrence)
                }
            }
            Self::GraphConnector { line_index, .. } => format!("graph_connector:{line_index}"),
            Self::Separator { line_index } => format!("separator:{line_index}"),
        }
    }
}

#[cfg(test)]
#[derive(Debug)]
pub struct GitLogData {
    pub rows: Vec<GitLogRow>,
    pub commit_count: usize,
}

/// Explains why a commit in the Git log cannot be modified via Inject or Amend.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommitEditBlockReason {
    /// Remote reachability and history editability are still being resolved.
    Loading,
    /// Commit is already reachable from `@{u}`, `@{push}`, or a remote-tracking ref.
    OnRemote,
    /// Rewriting this commit requires rebasing across one or more merge commits.
    MergeInRebaseRange,
    /// Commit is on another local branch rather than reachable from `HEAD`.
    NotOnHead,
    /// Remote reachability could not be verified, so edits stay disabled.
    Unknown,
}

/// Snapshot of which commits reachable from `HEAD` can be safely rewritten locally.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CommitEditability {
    /// Still computing in the background metadata worker.
    Loading,
    /// No remote/upstream refs exist and no merge commits are reachable from `HEAD`.
    AllEditable,
    /// Every commit in `editable` can be edited; all others are blocked for `other_reason`.
    Partitioned {
        editable: HashSet<String>,
        other_reason: CommitEditBlockReason,
    },
    /// Both a local merge commit and remote refs exist: commits in `editable` are editable,
    /// remaining commits in `unpushed` are blocked by merges, and all others are on remote.
    Mixed {
        editable: HashSet<String>,
        unpushed: HashSet<String>,
    },
    /// Multi-branch graph classification.
    /// - Commits in `not_on_head` are always blocked with `NotOnHead`.
    /// - When `editable` is `Some(set)`, only commits in `set` are editable; when `None`,
    ///   every commit on `HEAD` is editable (local-only linear `HEAD`).
    /// - Remaining commits in `unpushed_head` are blocked with `MergeInRebaseRange`, and
    ///   all other non-editable commits fall back to `head_fallback`.
    Graph {
        editable: Option<HashSet<String>>,
        not_on_head: HashSet<String>,
        unpushed_head: Option<HashSet<String>>,
        head_fallback: CommitEditBlockReason,
    },
    /// Editability check failed; fail closed so edit buttons remain disabled.
    Unknown,
}

impl CommitEditability {
    /// Returns `None` when `full_hash` can be modified locally, or the reason it is blocked.
    pub fn block_reason(&self, full_hash: &str) -> Option<CommitEditBlockReason> {
        match self {
            Self::Loading => Some(CommitEditBlockReason::Loading),
            Self::AllEditable => None,
            Self::Partitioned {
                editable,
                other_reason,
            } => (!editable.contains(full_hash)).then_some(*other_reason),
            Self::Mixed { editable, unpushed } => {
                if editable.contains(full_hash) {
                    None
                } else if unpushed.contains(full_hash) {
                    Some(CommitEditBlockReason::MergeInRebaseRange)
                } else {
                    Some(CommitEditBlockReason::OnRemote)
                }
            }
            Self::Graph {
                editable,
                not_on_head,
                unpushed_head,
                head_fallback,
            } => {
                if not_on_head.contains(full_hash) {
                    Some(CommitEditBlockReason::NotOnHead)
                } else if match editable {
                    Some(set) => set.contains(full_hash),
                    None => true,
                } {
                    None
                } else if unpushed_head
                    .as_ref()
                    .is_some_and(|unpushed| unpushed.contains(full_hash))
                {
                    Some(CommitEditBlockReason::MergeInRebaseRange)
                } else {
                    Some(*head_fallback)
                }
            }
            Self::Unknown => Some(CommitEditBlockReason::Unknown),
        }
    }
}

#[derive(Debug)]
pub enum GitLogEvent {
    UpstreamBases(HashSet<String>),
    Editability(CommitEditability),
    Meta {
        android_repo: Option<PathBuf>,
        main_dirty: bool,
        parent_repo: Option<PathBuf>,
        submodules: Vec<SubmoduleInfo>,
    },
    CommitsBatch(Vec<GitLogCommit>),
    GraphBatch(Vec<GitLogGraphLine>),
    /// Replaces all rows after the header section in `GitLogMode::LocalBranches`.
    /// A fast `HEAD`-only preview (`is_final == false`) may arrive first and is
    /// later superseded atomically by the full multi-branch result (`is_final == true`).
    LocalBranchesReplace {
        items: Vec<GitLogLocalBranchesItem>,
        is_final: bool,
    },
    Error(String),
    Done {
        elapsed_ms: f32,
    },
}

/// Handle to a background streaming `git log` load. Dropping or calling `cancel()`
/// stops the worker and kills any registered `git` subprocess trees immediately.
pub struct GitLogStreamHandle {
    pub rx: Receiver<GitLogEvent>,
    cancel: Arc<LfsCancelToken>,
}

impl GitLogStreamHandle {
    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    #[cfg(test)]
    pub(crate) fn from_receiver(rx: Receiver<GitLogEvent>) -> Self {
        Self {
            rx,
            cancel: Arc::new(LfsCancelToken::new()),
        }
    }
}

impl Drop for GitLogStreamHandle {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// Handle to a cancellable background Git log helper task (such as previews,
/// amend preparation, or diff request resolution). Dropping or calling `cancel()`
/// immediately terminates any registered child processes.
pub struct GitLogTaskHandle<T> {
    pub rx: Receiver<T>,
    cancel: Arc<LfsCancelToken>,
}

impl<T> GitLogTaskHandle<T> {
    pub fn cancel(&self) {
        self.cancel.cancel();
    }
}

impl<T> Drop for GitLogTaskHandle<T> {
    fn drop(&mut self) {
        self.cancel();
    }
}

pub struct GitLogPreviewResult {
    pub generation: u64,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirtyFileItem {
    pub status_xy: String,
    pub path: PathBuf,
    pub orig_path: Option<PathBuf>,
    pub is_untracked: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GitLogMutationOutcome {
    Succeeded { summary: String, has_warnings: bool },
    Cancelled(String),
    Failed(String),
}

#[cfg(test)]
#[derive(Debug)]
pub enum GitLogMutationEvent {
    Output(String),
    Finished(GitLogMutationOutcome),
}

const MUTATION_BUFFER_CAP_BYTES: usize = 1024 * 1024;

#[derive(Default)]
struct MutationChannelState {
    chunks: VecDeque<String>,
    buffered_bytes: usize,
    dropped_earlier: bool,
    outcome: Option<GitLogMutationOutcome>,
    finished: bool,
}

impl MutationChannelState {
    fn push_chunk(&mut self, mut chunk: String) {
        if chunk.is_empty() || self.finished {
            return;
        }
        if chunk.len() > MUTATION_BUFFER_CAP_BYTES {
            let mut cut = chunk.len() - MUTATION_BUFFER_CAP_BYTES;
            while cut < chunk.len() && !chunk.is_char_boundary(cut) {
                cut += 1;
            }
            if cut > 0 {
                chunk.drain(..cut);
            }
            self.chunks.clear();
            self.buffered_bytes = 0;
            self.dropped_earlier = true;
        }
        self.buffered_bytes += chunk.len();
        self.chunks.push_back(chunk);
        while self.buffered_bytes > MUTATION_BUFFER_CAP_BYTES && self.chunks.len() > 1 {
            if let Some(evicted) = self.chunks.pop_front() {
                self.buffered_bytes = self.buffered_bytes.saturating_sub(evicted.len());
                self.dropped_earlier = true;
            }
        }
    }
}

pub(crate) struct GitLogMutationDrain {
    pub(crate) dropped_earlier: bool,
    pub(crate) chunks: Vec<String>,
    pub(crate) outcome: Option<GitLogMutationOutcome>,
    pub(crate) disconnected: bool,
}

/// Handle for a running Inject or Amend background mutation, backed by a
/// drop-oldest bounded tail buffer so slow or paused UI rendering cannot stall
/// the mutating `git` subprocess, plus process-tree cancellation.
pub struct GitLogMutationHandle {
    state: Arc<Mutex<MutationChannelState>>,
    #[cfg(test)]
    test_rx: Option<Receiver<GitLogMutationEvent>>,
    cancel: Arc<LfsCancelToken>,
    repaint_pending: Arc<AtomicBool>,
}

impl GitLogMutationHandle {
    #[cfg(test)]
    pub(crate) fn from_parts(
        rx: Receiver<GitLogMutationEvent>,
        cancel: Arc<LfsCancelToken>,
    ) -> Self {
        Self {
            state: Arc::new(Mutex::new(MutationChannelState::default())),
            test_rx: Some(rx),
            cancel,
            repaint_pending: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Clears the coalesced repaint wakeup flag before draining so newly
    /// emitted events after the drain are guaranteed to wake the UI.
    pub(crate) fn clear_repaint_pending(&self) {
        self.repaint_pending.store(false, Ordering::SeqCst);
    }

    pub(crate) fn drain_pending(&self) -> GitLogMutationDrain {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        #[cfg(test)]
        if let Some(rx) = &self.test_rx {
            loop {
                match rx.try_recv() {
                    Ok(GitLogMutationEvent::Output(chunk)) => state.push_chunk(chunk),
                    Ok(GitLogMutationEvent::Finished(outcome)) => {
                        state.outcome = Some(outcome);
                        state.finished = true;
                        break;
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        state.finished = true;
                        break;
                    }
                }
            }
        }
        let dropped_earlier = std::mem::take(&mut state.dropped_earlier);
        let chunks: Vec<String> = state.chunks.drain(..).collect();
        state.buffered_bytes = 0;
        let outcome = state.outcome.take();
        let disconnected = state.finished && outcome.is_none();
        GitLogMutationDrain {
            dropped_earlier,
            chunks,
            outcome,
            disconnected,
        }
    }

    pub fn cancel(&self) {
        self.cancel.cancel_graceful();
    }
}

fn wait_registered_child(
    cancel: &LfsCancelToken,
    child: &mut std::process::Child,
) -> std::io::Result<Option<ExitStatus>> {
    loop {
        if cancel.is_cancelled() {
            cancel.terminate_and_clear(child);
            return Ok(None);
        }
        match cancel.try_wait_and_clear(child) {
            Ok(Some(status)) => return Ok((!cancel.is_cancelled()).then_some(status)),
            Ok(None) => thread::sleep(Duration::from_millis(5)),
            Err(err) => {
                cancel.terminate_and_clear(child);
                return Err(err);
            }
        }
    }
}

fn run_cmd_output(
    cmd: &mut Command,
    cancel: Option<&LfsCancelToken>,
) -> std::io::Result<Option<std::process::Output>> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("GIT_TERMINAL_PROMPT", "0");
    let Some(cancel) = cancel else {
        return cmd.output().map(Some);
    };
    if cancel.is_cancelled() {
        return Ok(None);
    }
    configure_fast_process_group(cmd);
    let mut child = cmd.spawn()?;
    if !cancel.register_pid(child.id()) {
        let _ = child.kill();
        let _ = child.wait();
        return Ok(None);
    }
    let stdout = child.stdout.take();
    let stderr_collector = child
        .stderr
        .take()
        .and_then(|s| spawn_stderr_collector(s, SUBPROCESS_STDERR_CAP));
    let mut out_bytes = Vec::new();
    if let Some(mut so) = stdout {
        let mut buf = [0u8; 8192];
        loop {
            if cancel.is_cancelled() {
                cancel.terminate_and_clear(&mut child);
                return Ok(None);
            }
            match so.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => out_bytes.extend_from_slice(&buf[..n]),
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(err) => {
                    cancel.terminate_and_clear(&mut child);
                    return Err(err);
                }
            }
        }
    }
    let Some(status) = wait_registered_child(cancel, &mut child)? else {
        return Ok(None);
    };
    let err_bytes = finish_stderr(
        stderr_collector,
        SUBPROCESS_STDERR_CAP,
        SUBPROCESS_STDERR_DRAIN_WAIT,
    );
    Ok(Some(std::process::Output {
        status,
        stdout: out_bytes,
        stderr: err_bytes,
    }))
}

fn run_cmd_status(
    cmd: &mut Command,
    cancel: Option<&LfsCancelToken>,
) -> std::io::Result<Option<ExitStatus>> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .env("GIT_TERMINAL_PROMPT", "0");
    let Some(cancel) = cancel else {
        return cmd.status().map(Some);
    };
    if cancel.is_cancelled() {
        return Ok(None);
    }
    configure_isolated_process_group(cmd);
    let mut child = cmd.spawn()?;
    if !cancel.register_pid(child.id()) {
        let _ = child.kill();
        let _ = child.wait();
        return Ok(None);
    }
    wait_registered_child(cancel, &mut child)
}

/// Returns `true` as soon as `cmd` writes a single byte to stdout, terminating
/// the child process group immediately instead of buffering full output.
fn command_has_any_stdout_byte(cmd: &mut Command, cancel: &LfsCancelToken) -> bool {
    if cancel.is_cancelled() {
        return false;
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .env("GIT_TERMINAL_PROMPT", "0");
    configure_isolated_process_group(cmd);
    let Ok(mut child) = cmd.spawn() else {
        return false;
    };
    if !cancel.register_pid(child.id()) {
        let _ = child.kill();
        let _ = child.wait();
        return false;
    }
    if let Some(mut stdout) = child.stdout.take() {
        let mut byte = [0u8; 1];
        loop {
            if cancel.is_cancelled() {
                cancel.terminate_and_clear(&mut child);
                return false;
            }
            match stdout.read(&mut byte) {
                Ok(1) => {
                    cancel.terminate_and_clear(&mut child);
                    return !cancel.is_cancelled();
                }
                Ok(_) => break,
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    cancel.terminate_and_clear(&mut child);
                    return false;
                }
            }
        }
    }
    let _ = wait_registered_child(cancel, &mut child);
    false
}

fn strip_trailing_line_endings(mut raw: &[u8]) -> &[u8] {
    while let Some(&last) = raw.last() {
        if last == b'\n' || last == b'\r' {
            raw = &raw[..raw.len() - 1];
        } else {
            break;
        }
    }
    raw
}

fn resolve_head_hash(repo_root: &Path, cancel: Option<&LfsCancelToken>) -> Option<String> {
    let mut cmd = git_command(repo_root);
    cmd.args(["rev-parse", "--verify", "HEAD", "--"]);
    let output = run_cmd_output(&mut cmd, cancel).ok()??;
    if !output.status.success() {
        return None;
    }
    let trimmed = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!trimmed.is_empty()).then_some(trimmed)
}

pub fn build_header_rows(
    android_repo: Option<PathBuf>,
    main_dirty: bool,
    parent_repo: Option<PathBuf>,
    submodules: &[SubmoduleInfo],
) -> Vec<GitLogRow> {
    let dirty_submodules: Vec<SubmoduleInfo> =
        submodules.iter().filter(|s| s.dirty).cloned().collect();
    let mut rows = Vec::with_capacity(dirty_submodules.len() + 5);
    if let Some(repo_top) = android_repo {
        rows.push(GitLogRow::AndroidRepo(repo_top));
    }
    if !submodules.is_empty() && (!dirty_submodules.is_empty() || main_dirty) {
        rows.push(GitLogRow::AllSubmodules);
    }
    if main_dirty {
        rows.push(GitLogRow::LocalChanges);
    }
    if let Some(parent) = parent_repo {
        rows.push(GitLogRow::ParentRepo(parent));
    }
    for sub in dirty_submodules {
        rows.push(GitLogRow::DirtySubmodule(sub));
    }
    if !submodules.is_empty() {
        rows.push(GitLogRow::SubmodulesMenu);
    }
    rows
}

/// Spawns a cancellable streaming loader in `GitLogMode::Standard`.
pub fn spawn_git_log_stream(
    notifier: crate::RepaintNotifier,
    repo_root: PathBuf,
    subdir: Option<PathBuf>,
) -> GitLogStreamHandle {
    spawn_git_log_stream_with_mode(notifier, repo_root, subdir, GitLogMode::Standard)
}

/// Spawns a cancellable streaming loader that immediately streams `git log`
/// entries in batches while resolving upstream merge-bases, dirty status, and
/// submodules in parallel so the UI renders the first commits without waiting
/// for all 5,000 commits or untracked-file scans to finish.
pub fn spawn_git_log_stream_with_mode(
    notifier: crate::RepaintNotifier,
    repo_root: PathBuf,
    subdir: Option<PathBuf>,
    mode: GitLogMode,
) -> GitLogStreamHandle {
    let (tx, rx) = mpsc::channel();
    let cancel = Arc::new(LfsCancelToken::new());
    let cancel_worker = Arc::clone(&cancel);

    thread::spawn(move || {
        let start = Instant::now();
        if cancel_worker.is_cancelled() {
            return;
        }
        // Check for an enclosing `.repo/` directory immediately (pure ancestor
        // `stat()` walk, no git subprocesses) and emit an early `Meta` event so
        // `[Open repo]` appears before `git log` or dirty checks finish.
        let android_repo = crate::repo_top::find_android_repo_top(&repo_root).ok();
        let sent_early_meta = android_repo.is_some();
        if sent_early_meta && !cancel_worker.is_cancelled() {
            let _ = tx.send(GitLogEvent::Meta {
                android_repo: android_repo.clone(),
                main_dirty: false,
                parent_repo: None,
                submodules: Vec::new(),
            });
            notifier.request_repaint();
        }
        let head_sha = resolve_head_hash(&repo_root, Some(&cancel_worker));
        let has_head = head_sha.is_some();
        if cancel_worker.is_cancelled() {
            return;
        }

        let has_subdir = non_trivial_subdir(subdir.as_deref()).is_some();
        // When `LocalBranches` runs on the repo root with a commit at `HEAD`,
        // `stream_local_branches` derives editability directly from the single
        // `--not --remotes` walk whenever remote refs cover `@{u}` and `@{push}`,
        // avoiding redundant 12k-ref walks and a slow `merge-base HEAD @{u}`.
        let delegate_editability_to_stream =
            mode == GitLogMode::LocalBranches && has_head && !has_subdir;

        // Run editability/merge-base traversal independently of dirty/parent/submodule
        // metadata and commit streaming so header rows appear promptly without waiting
        // on full submodule scans or editability history walks.
        let edit_handle = (!delegate_editability_to_stream).then(|| {
            let edit_tx = tx.clone();
            let edit_notifier = notifier.clone();
            let edit_root = repo_root.clone();
            let edit_subdir = subdir.clone();
            let edit_cancel = Arc::clone(&cancel_worker);
            thread::spawn(move || {
                if edit_cancel.is_cancelled() {
                    return;
                }
                if !has_head {
                    if mode.shows_all_local_branches() {
                        // On an unborn orphan branch, commits on other local branches are
                        // still visible in multi-branch modes, but none can be rewritten on HEAD.
                        let _ = edit_tx.send(GitLogEvent::Editability(
                            CommitEditability::Partitioned {
                                editable: HashSet::new(),
                                other_reason: CommitEditBlockReason::NotOnHead,
                            },
                        ));
                        edit_notifier.request_repaint();
                    }
                    return;
                }
                // `LocalBranches` already tags `HEAD`'s nearest remote boundary via
                // `--boundary`, so only compute `merge-base HEAD @{u}` when `@{u}`
                // resolves outside `refs/remotes/` (e.g. tracking a local branch).
                let fetch_upstream_bases = if mode == GitLogMode::LocalBranches {
                    !matches!(
                        classify_tracking_ref(&edit_root, "@{u}", &edit_cancel),
                        Ok(TrackingRefScope::Remote | TrackingRefScope::Missing)
                    )
                } else {
                    true
                };
                emit_fallback_editability(
                    &edit_root,
                    edit_subdir.as_deref(),
                    DEFAULT_MAX_COMMITS,
                    mode,
                    fetch_upstream_bases,
                    &edit_cancel,
                    &edit_tx,
                    &edit_notifier,
                );
            })
        });

        let meta_tx = tx.clone();
        let meta_notifier = notifier.clone();
        let meta_root = repo_root.clone();
        let meta_cancel = Arc::clone(&cancel_worker);
        let meta_android_repo = android_repo;
        let meta_handle = thread::spawn(move || {
            if meta_cancel.is_cancelled() {
                return;
            }
            thread::scope(|scope| {
                let sub_handle = scope.spawn(|| load_submodules(&meta_root, &meta_cancel));
                let parent_repo = get_parent_repo(&meta_root, Some(meta_cancel.as_ref()));
                let main_dirty = is_repo_dirty(&meta_root, has_head, &meta_cancel);
                if (!sent_early_meta || main_dirty || parent_repo.is_some())
                    && !meta_cancel.is_cancelled()
                {
                    let _ = meta_tx.send(GitLogEvent::Meta {
                        android_repo: meta_android_repo.clone(),
                        main_dirty,
                        parent_repo: parent_repo.clone(),
                        submodules: Vec::new(),
                    });
                    meta_notifier.request_repaint();
                }
                let submodules = sub_handle.join().unwrap_or_default();
                if !submodules.is_empty() && !meta_cancel.is_cancelled() {
                    let _ = meta_tx.send(GitLogEvent::Meta {
                        android_repo: meta_android_repo,
                        main_dirty,
                        parent_repo,
                        submodules,
                    });
                    meta_notifier.request_repaint();
                }
            });
        });

        if has_head || mode.shows_all_local_branches() {
            let res = if delegate_editability_to_stream {
                stream_local_branches(
                    &repo_root,
                    subdir.as_deref(),
                    DEFAULT_MAX_COMMITS,
                    head_sha.as_deref(),
                    true,
                    &cancel_worker,
                    &tx,
                    &notifier,
                )
            } else {
                stream_commits(
                    &repo_root,
                    subdir.as_deref(),
                    DEFAULT_MAX_COMMITS,
                    mode,
                    head_sha.as_deref(),
                    &cancel_worker,
                    &tx,
                    &notifier,
                )
            };
            if let Err(err) = res {
                if !cancel_worker.is_cancelled() {
                    let _ = tx.send(GitLogEvent::Error(err));
                    notifier.request_repaint();
                }
            }
        }

        if let Some(handle) = edit_handle {
            let _ = handle.join();
        }
        let _ = meta_handle.join();
        if !cancel_worker.is_cancelled() {
            let _ = tx.send(GitLogEvent::Done {
                elapsed_ms: start.elapsed().as_secs_f32() * 1000.0,
            });
            notifier.request_repaint();
        }
    });

    GitLogStreamHandle { rx, cancel }
}

fn build_git_log_command(repo_root: &Path, subdir: Option<&Path>, max_commits: usize) -> Command {
    let mut cmd = git_literal_command(repo_root);
    cmd.args([
        "log",
        "-z",
        "--encoding=UTF-8",
        "--no-show-signature",
        "--decorate=full",
        SHORT_HASH_ABBREV_ARG,
        "-n",
        &max_commits.to_string(),
        "--date=format:%Y-%m-%d %H:%M:%S",
        "--format=%H%x1f%h%x1f%ad%x1f%aE%x1f%D%x1f%s",
    ]);
    if let Some(sub) = non_trivial_subdir(subdir) {
        cmd.arg("--").arg(sub);
    }
    cmd
}

/// Builds the `git log --graph` command covering all local branches (plus `HEAD`
/// when `has_head` is true, supporting detached `HEAD`) with ANSI color enabled.
///
/// The format string embeds NUL-delimited (`%x00`) fields after git's graph
/// prefix inside `\n`-terminated lines; Git commit headers, ref names, and
/// subjects cannot contain NUL bytes, so field boundaries remain unambiguous
/// regardless of control characters in emails or commit subjects.
fn build_git_log_graph_command(
    repo_root: &Path,
    subdir: Option<&Path>,
    max_commits: usize,
    has_head: bool,
) -> Command {
    let mut cmd = git_literal_command(repo_root);
    cmd.args(["log", "--graph", "--branches"]);
    if has_head {
        cmd.arg("HEAD");
    }
    cmd.args([
        "--color=always",
        "--encoding=UTF-8",
        "--no-show-signature",
        "--decorate=short",
        SHORT_HASH_ABBREV_ARG,
        "-n",
        &max_commits.to_string(),
        "--date=format:%Y-%m-%d %H:%M:%S",
        "--format=%x00%H%x00%h%x00%ad%x00%aE%x00%C(auto)%d%C(reset)%x00%D%x00%s",
        "--",
    ]);
    if let Some(sub) = non_trivial_subdir(subdir) {
        cmd.arg(sub);
    }
    cmd
}

fn build_local_branches_log_command(
    repo_root: &Path,
    subdir: Option<&Path>,
    max_commits: usize,
    all_branches: bool,
    has_head: bool,
) -> Command {
    let mut cmd = git_literal_command(repo_root);
    cmd.arg("log");
    // List `HEAD` before `--branches` so `--source` prefers `HEAD` on tip and
    // equal-date ties when a pathspec simplifies a branch tip away (in Git's
    // date-ordered walk, a strictly newer diverged branch may still claim a
    // shared ancestor commit first).
    if has_head {
        cmd.arg("HEAD");
    }
    if all_branches {
        cmd.arg("--branches");
    }
    cmd.args([
        "--not",
        "--remotes",
        "--boundary",
        "--parents",
        "--source",
        "-z",
        "--encoding=UTF-8",
        "--no-show-signature",
        "--decorate=full",
        SHORT_HASH_ABBREV_ARG,
        "-n",
        &max_commits.to_string(),
        "--date=format:%Y-%m-%d %H:%M:%S",
        LOCAL_BRANCHES_LOG_FORMAT,
        "--",
    ]);
    if let Some(sub) = non_trivial_subdir(subdir) {
        cmd.arg(sub);
    }
    cmd
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct LocalBranchTip {
    sha: String,
    short_name: String,
    is_head: bool,
}

#[derive(Clone, Debug)]
struct ParsedLocalBranchCommit {
    is_boundary: bool,
    source: String,
    parents: Vec<String>,
    commit: GitLogCommit,
}

fn parse_local_branch_record(record: &[u8]) -> Option<ParsedLocalBranchCommit> {
    if record.is_empty() {
        return None;
    }
    // Strip the `%m`, `%S`, and `%P` prefix fields on ASCII `\x1f` so the
    // remainder delegates directly to `parse_git_log_record`.
    let first_sep = record.iter().position(|&b| b == 0x1f)?;
    let mark = record[..first_sep].trim_ascii();
    let rest = &record[first_sep + 1..];
    let second_sep = rest.iter().position(|&b| b == 0x1f)?;
    let source = String::from_utf8_lossy(rest[..second_sep].trim_ascii()).into_owned();
    let rest = &rest[second_sep + 1..];
    let third_sep = rest.iter().position(|&b| b == 0x1f)?;
    let parents_bytes = &rest[..third_sep];
    let commit_bytes = &rest[third_sep + 1..];
    let commit = parse_git_log_record(commit_bytes, &HashSet::new())?;
    let parents = String::from_utf8_lossy(parents_bytes)
        .split_whitespace()
        .map(str::to_owned)
        .collect();
    Some(ParsedLocalBranchCommit {
        is_boundary: mark == b"-",
        source,
        parents,
        commit,
    })
}

fn collect_local_branch_records(
    repo_root: &Path,
    subdir: Option<&Path>,
    max_commits: usize,
    all_branches: bool,
    has_head: bool,
    cancel: &LfsCancelToken,
) -> Result<Option<Vec<ParsedLocalBranchCommit>>, String> {
    let mut cmd =
        build_local_branches_log_command(repo_root, subdir, max_commits, all_branches, has_head);
    let Some(output) = run_cmd_output(&mut cmd, Some(cancel))
        .map_err(|err| format!("Failed to invoke git log: {err}"))?
    else {
        return Ok(None);
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("git log failed: {}", stderr.trim()));
    }
    let records = output
        .stdout
        .split(|&b| b == 0)
        .filter_map(parse_local_branch_record)
        .collect();
    Ok(Some(records))
}

/// Lists `HEAD` first (attached or detached) followed by all remaining local
/// branches ordered by descending committer date. Uses `%(HEAD)` in a single
/// `for-each-ref` call to detect the checked-out branch, falling back to
/// `rev-parse HEAD` only when `HEAD` is detached or outside `refs/heads/` so
/// mid-flight detached-`HEAD` moves are still observed. Keeping `HEAD` first
/// ensures the authoritative multi-branch replacement appends cleanly beneath
/// the fast `HEAD` preview without shifting rows.
fn list_local_branch_tips(
    repo_root: &Path,
    has_head: bool,
    cancel: &LfsCancelToken,
) -> Result<Option<Vec<LocalBranchTip>>, String> {
    let mut cmd = git_command(repo_root);
    cmd.args([
        "for-each-ref",
        "--sort=-committerdate",
        "--format=%(HEAD)%00%(objectname)%00%(refname)",
        "refs/heads",
    ]);
    let Some(output) = run_cmd_output(&mut cmd, Some(cancel))
        .map_err(|err| format!("Failed to list local branches: {err}"))?
    else {
        return Ok(None);
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("git for-each-ref failed: {}", stderr.trim()));
    }

    let mut head_tip = None;
    let mut other_tips = Vec::new();
    for line in output.stdout.split(|&b| b == b'\n') {
        let line = strip_trailing_line_endings(line);
        if line.is_empty() {
            continue;
        }
        let mut fields = line.splitn(3, |&b| b == 0);
        let (Some(head_mark), Some(sha_bytes), Some(ref_bytes)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let is_head = has_head && head_mark == b"*";
        let sha = String::from_utf8_lossy(sha_bytes).into_owned();
        let full_ref = String::from_utf8_lossy(ref_bytes);
        let short_name = full_ref
            .strip_prefix("refs/heads/")
            .unwrap_or(full_ref.as_ref())
            .to_owned();
        let tip = LocalBranchTip {
            sha,
            short_name,
            is_head,
        };
        if is_head && head_tip.is_none() {
            head_tip = Some(tip);
        } else {
            other_tips.push(tip);
        }
    }
    if has_head && head_tip.is_none() {
        if let Some(sha) = resolve_head_hash(repo_root, Some(cancel)) {
            head_tip = Some(LocalBranchTip {
                sha,
                short_name: "HEAD".to_owned(),
                is_head: true,
            });
        } else if cancel.is_cancelled() {
            return Ok(None);
        }
    }
    let mut tips = Vec::with_capacity(other_tips.len() + usize::from(head_tip.is_some()));
    if let Some(tip) = head_tip {
        tips.push(tip);
    }
    tips.extend(other_tips);
    Ok(Some(tips))
}

fn collect_reachable_group(
    nodes: &[ParsedLocalBranchCommit],
    index_by_sha: &HashMap<&str, usize>,
    start_indices: &[usize],
    stop_at: Option<&HashSet<usize>>,
) -> (Vec<usize>, Vec<usize>) {
    let mut visited = HashSet::new();
    let mut stack: Vec<usize> = start_indices.to_vec();
    let mut local_indices = Vec::new();
    let mut boundary_indices = Vec::new();
    while let Some(idx) = stack.pop() {
        if !visited.insert(idx) {
            continue;
        }
        if stop_at.is_some_and(|stop| stop.contains(&idx)) {
            continue;
        }
        let node = &nodes[idx];
        if node.is_boundary {
            boundary_indices.push(idx);
            continue;
        }
        local_indices.push(idx);
        for parent in &node.parents {
            if let Some(&parent_idx) = index_by_sha.get(parent.as_str()) {
                if !visited.contains(&parent_idx) {
                    stack.push(parent_idx);
                }
            }
        }
    }
    // Preserve `git log`'s reverse-chronological emission order within each group.
    local_indices.sort_unstable();
    boundary_indices.sort_unstable();
    (local_indices, boundary_indices)
}

fn append_local_branch_group(
    items: &mut Vec<GitLogLocalBranchesItem>,
    nodes: &[ParsedLocalBranchCommit],
    local_indices: &[usize],
    boundary_indices: &[usize],
    mark_boundaries: bool,
    occurrences: &mut HashMap<String, usize>,
) {
    if local_indices.is_empty() {
        return;
    }
    if !items.is_empty() {
        items.push(GitLogLocalBranchesItem::Separator);
    }
    for &idx in local_indices.iter().chain(boundary_indices.iter()) {
        let node = &nodes[idx];
        let mut commit = node.commit.clone();
        if node.is_boundary && mark_boundaries {
            commit.is_upstream_base = true;
        }
        let count = occurrences.entry(commit.full_hash.clone()).or_insert(0);
        commit.occurrence = *count;
        *count += 1;
        items.push(GitLogLocalBranchesItem::Commit(commit));
    }
}

fn build_local_branches_head_preview(
    nodes: &[ParsedLocalBranchCommit],
    max_commits: usize,
) -> Vec<GitLogLocalBranchesItem> {
    let mut local_indices = Vec::new();
    let mut boundary_indices = Vec::new();
    for (idx, node) in nodes.iter().enumerate() {
        if node.is_boundary {
            boundary_indices.push(idx);
        } else {
            local_indices.push(idx);
        }
    }
    // Only tag boundary commits as upstream bases when the `-n` safety cap was
    // not reached, so a cutoff in a huge repo without remotes is not mislabeled.
    let mark_boundaries = local_indices.len() < max_commits;
    let mut items = Vec::new();
    let mut occurrences = HashMap::new();
    append_local_branch_group(
        &mut items,
        nodes,
        &local_indices,
        &boundary_indices,
        mark_boundaries,
        &mut occurrences,
    );
    items
}

struct LocalBranchGroupEmitter<'a> {
    nodes: &'a [ParsedLocalBranchCommit],
    index_by_sha: &'a HashMap<&'a str, usize>,
    mark_boundaries: bool,
    max_commits: usize,
    max_emitted_commits: usize,
    dedup_shared: bool,
    items: Vec<GitLogLocalBranchesItem>,
    emitted_commits: usize,
    occurrences: HashMap<String, usize>,
    emitted_local: HashSet<usize>,
}

impl<'a> LocalBranchGroupEmitter<'a> {
    fn emit_from(&mut self, starts: &[usize]) {
        if starts.is_empty() || self.emitted_commits >= self.max_emitted_commits {
            return;
        }
        if self.emitted_commits >= self.max_commits {
            self.dedup_shared = true;
        }
        let stop_at = self.dedup_shared.then_some(&self.emitted_local);
        let (mut local_indices, mut boundary_indices) =
            collect_reachable_group(self.nodes, self.index_by_sha, starts, stop_at);
        // Once repeating shared unpushed ancestors across forked branches would
        // exceed `max_commits`, switch to stopping at already-emitted local
        // commits so later branches keep their unique commits within the
        // `2 * max_commits` row cap in O(N + B).
        let full_budget = self.max_commits.saturating_sub(self.emitted_commits);
        if !self.dedup_shared
            && !self.emitted_local.is_empty()
            && local_indices.len().saturating_add(boundary_indices.len()) > full_budget
        {
            self.dedup_shared = true;
            let (dedup_local, dedup_boundary) = collect_reachable_group(
                self.nodes,
                self.index_by_sha,
                starts,
                Some(&self.emitted_local),
            );
            local_indices = dedup_local;
            boundary_indices = dedup_boundary;
        }
        if local_indices.is_empty() {
            return;
        }
        let remaining = self.max_emitted_commits.saturating_sub(self.emitted_commits);
        if local_indices.len() > remaining {
            local_indices.truncate(remaining);
            boundary_indices.clear();
        } else {
            boundary_indices.truncate(remaining - local_indices.len());
        }
        self.emitted_commits += local_indices.len() + boundary_indices.len();
        self.emitted_local.extend(local_indices.iter().copied());
        append_local_branch_group(
            &mut self.items,
            self.nodes,
            &local_indices,
            &boundary_indices,
            self.mark_boundaries,
            &mut self.occurrences,
        );
    }
}

fn group_local_branch_commits(
    tips: &[LocalBranchTip],
    nodes: &[ParsedLocalBranchCommit],
    max_commits: usize,
    has_subdir: bool,
) -> Vec<GitLogLocalBranchesItem> {
    let mut index_by_sha: HashMap<&str, usize> = HashMap::with_capacity(nodes.len());
    let mut local_by_source: HashMap<&str, Vec<usize>> = HashMap::new();
    let mut local_count = 0usize;
    for (idx, node) in nodes.iter().enumerate() {
        index_by_sha
            .entry(node.commit.full_hash.as_str())
            .or_insert(idx);
        if !node.is_boundary {
            local_count += 1;
            if has_subdir {
                local_by_source
                    .entry(node.source.as_str())
                    .or_default()
                    .push(idx);
            }
        }
    }
    let mut emitter = LocalBranchGroupEmitter {
        nodes,
        index_by_sha: &index_by_sha,
        mark_boundaries: local_count < max_commits,
        max_commits,
        max_emitted_commits: max_commits.saturating_mul(2),
        dedup_shared: false,
        items: Vec::new(),
        emitted_commits: 0,
        occurrences: HashMap::new(),
        emitted_local: HashSet::new(),
    };

    for tip in tips {
        if let Some(&tip_idx) = index_by_sha.get(tip.sha.as_str()) {
            // Skip clean branches and lower branches whose tip is already shown
            // inside an earlier stacked branch or equal-tip ref.
            if !nodes[tip_idx].is_boundary && !emitter.emitted_local.contains(&tip_idx) {
                emitter.emit_from(&[tip_idx]);
            }
        } else if has_subdir {
            // When a pathspec simplifies a branch's tip away, pick up any
            // remaining local commits attributed to this tip via `--source`.
            let mut starts = Vec::new();
            let source_keys: &[&str] = if tip.is_head && tip.short_name != "HEAD" {
                &["HEAD", tip.short_name.as_str()]
            } else {
                &[tip.short_name.as_str()]
            };
            for key in source_keys {
                if let Some(indices) = local_by_source.get(key) {
                    starts.extend(
                        indices
                            .iter()
                            .copied()
                            .filter(|i| !emitter.emitted_local.contains(i)),
                    );
                }
            }
            emitter.emit_from(&starts);
        }
    }

    // Ensure no local commit returned by git is silently dropped if its tip was
    // absent (e.g. a branch moved mid-query or pathspec history simplified it).
    let mut orphan_by_source: Vec<Vec<usize>> = Vec::new();
    let mut orphan_pos: HashMap<&str, usize> = HashMap::new();
    for (idx, node) in nodes.iter().enumerate() {
        if node.is_boundary || emitter.emitted_local.contains(&idx) {
            continue;
        }
        if let Some(&pos) = orphan_pos.get(node.source.as_str()) {
            orphan_by_source[pos].push(idx);
        } else {
            orphan_pos.insert(node.source.as_str(), orphan_by_source.len());
            orphan_by_source.push(vec![idx]);
        }
    }
    for starts in orphan_by_source {
        let remaining: Vec<usize> = starts
            .into_iter()
            .filter(|idx| !emitter.emitted_local.contains(idx))
            .collect();
        emitter.emit_from(&remaining);
    }

    emitter.items
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TrackingRefScope {
    Missing,
    Remote,
    OutsideRemotes,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LocalBranchesRemoteScope {
    has_remote_refs: bool,
    upstream: TrackingRefScope,
    push: TrackingRefScope,
}

impl LocalBranchesRemoteScope {
    /// Returns `true` when `--not --remotes` already stops at every ref covered
    /// by `--not --remotes @{u} @{push}`, allowing editability to be derived
    /// directly from the `LocalBranches` log output without redundant walks.
    const fn covered_by_remotes(self) -> bool {
        self.has_remote_refs
            && !matches!(self.upstream, TrackingRefScope::OutsideRemotes)
            && !matches!(self.push, TrackingRefScope::OutsideRemotes)
    }

    const fn has_local_upstream(self) -> bool {
        matches!(self.upstream, TrackingRefScope::OutsideRemotes)
    }
}

fn classify_tracking_ref(
    repo_root: &Path,
    rev: &str,
    cancel: &LfsCancelToken,
) -> Result<TrackingRefScope, String> {
    let mut cmd = git_command(repo_root);
    cmd.args([
        "rev-parse",
        "--symbolic-full-name",
        "--verify",
        "--quiet",
        "--end-of-options",
        rev,
    ]);
    let Some(output) = run_cmd_output(&mut cmd, Some(cancel))
        .map_err(|err| format!("Failed to inspect tracking ref '{rev}': {err}"))?
    else {
        return Err("Cancelled.".into());
    };
    if output.status.success() {
        let full = String::from_utf8_lossy(&output.stdout);
        return if full.trim().starts_with("refs/remotes/") {
            Ok(TrackingRefScope::Remote)
        } else {
            Ok(TrackingRefScope::OutsideRemotes)
        };
    }
    if output.status.code() == Some(1)
        && output.stderr.iter().all(|b| b.is_ascii_whitespace())
    {
        return Ok(TrackingRefScope::Missing);
    }
    Err(format!(
        "Failed to inspect tracking ref '{rev}' ({}).",
        format_exit_status(output.status)
    ))
}

fn inspect_local_branches_remote_scope(
    repo_root: &Path,
    cancel: &LfsCancelToken,
) -> Result<LocalBranchesRemoteScope, String> {
    let has_remote_refs = has_any_remote_ref(repo_root, Some(cancel))?;
    let upstream = classify_tracking_ref(repo_root, "@{u}", cancel)?;
    let push = if has_remote_refs && !matches!(upstream, TrackingRefScope::OutsideRemotes) {
        classify_tracking_ref(repo_root, "@{push}", cancel)?
    } else {
        TrackingRefScope::Missing
    };
    Ok(LocalBranchesRemoteScope {
        has_remote_refs,
        upstream,
        push,
    })
}

/// Returns `false` when `HEAD` is the only local branch (or detached with zero
/// local branches), so `HEAD --branches` already equals `HEAD` alone and a
/// separate preview walk would be pure duplicate work.
fn should_spawn_head_preview(repo_root: &Path, cancel: &LfsCancelToken) -> bool {
    let mut cmd = git_command(repo_root);
    cmd.args(["for-each-ref", "--count=2", "--format=%(HEAD)", "refs/heads"]);
    let Ok(Some(output)) = run_cmd_output(&mut cmd, Some(cancel)) else {
        return false;
    };
    if !output.status.success() {
        return true;
    }
    let lines: Vec<&[u8]> = output
        .stdout
        .split(|&b| b == b'\n')
        .map(strip_trailing_line_endings)
        .filter(|l| !l.is_empty())
        .collect();
    !matches!(lines.as_slice(), [] | [b"*"])
}

/// Derives `CommitEditability` directly from an un-filtered (`subdir == None`)
/// `--not --remotes --boundary --parents` walk when `@{u}`/`@{push}` do not
/// lie outside `refs/remotes/`. Returns `None` when `max_commits` is reached or
/// a parent is missing so callers fall back to the standalone editability query.
fn derive_editability_from_nodes(
    nodes: &[ParsedLocalBranchCommit],
    head_sha: &str,
    max_commits: usize,
) -> Option<CommitEditability> {
    let mut index_by_sha: HashMap<&str, usize> = HashMap::with_capacity(nodes.len());
    let mut local_count = 0usize;
    for (idx, node) in nodes.iter().enumerate() {
        index_by_sha
            .entry(node.commit.full_hash.as_str())
            .or_insert(idx);
        if !node.is_boundary {
            local_count += 1;
        }
    }
    if local_count >= max_commits {
        return None;
    }
    let head_idx = match index_by_sha.get(head_sha) {
        Some(&idx) if !nodes[idx].is_boundary => idx,
        _ => {
            // `HEAD` is clean (excluded by `--not --remotes`) or moved after
            // resolution; failing closed marks all displayed local commits as
            // `NotOnHead` and boundaries as `OnRemote`.
            let not_on_head = nodes
                .iter()
                .filter(|n| !n.is_boundary)
                .map(|n| n.commit.full_hash.clone())
                .collect();
            return Some(CommitEditability::Graph {
                editable: Some(HashSet::new()),
                not_on_head,
                unpushed_head: None,
                head_fallback: CommitEditBlockReason::OnRemote,
            });
        }
    };

    let mut editable = HashSet::new();
    let mut hit_merge = false;
    let mut cur = head_idx;
    let mut seen_fp = HashSet::new();
    let mut steps = 0usize;
    while seen_fp.insert(cur) {
        let node = &nodes[cur];
        if steps > 0 && node.parents.len() >= 2 {
            hit_merge = true;
            break;
        }
        // `HEAD` itself remains editable via `git commit --amend` even when it
        // is a merge commit, while its ancestors require crossing that merge.
        editable.insert(node.commit.full_hash.clone());
        if node.parents.len() >= 2 {
            hit_merge = true;
            break;
        }
        let Some(first_parent) = node.parents.first() else {
            break;
        };
        let &parent_idx = index_by_sha.get(first_parent.as_str())?;
        if nodes[parent_idx].is_boundary {
            break;
        }
        cur = parent_idx;
        steps += 1;
    }

    let (head_reachable, _) = collect_reachable_group(nodes, &index_by_sha, &[head_idx], None);
    let head_set: HashSet<usize> = head_reachable.iter().copied().collect();
    let not_on_head = nodes
        .iter()
        .enumerate()
        .filter(|(idx, n)| !n.is_boundary && !head_set.contains(idx))
        .map(|(_, n)| n.commit.full_hash.clone())
        .collect();
    let unpushed_head = hit_merge.then(|| {
        head_reachable
            .iter()
            .map(|&idx| nodes[idx].commit.full_hash.clone())
            .collect()
    });
    Some(CommitEditability::Graph {
        editable: Some(editable),
        not_on_head,
        unpushed_head,
        head_fallback: CommitEditBlockReason::OnRemote,
    })
}

#[allow(clippy::too_many_arguments)]
fn emit_fallback_editability(
    repo_root: &Path,
    subdir: Option<&Path>,
    max_commits: usize,
    mode: GitLogMode,
    fetch_upstream_bases: bool,
    cancel: &LfsCancelToken,
    tx: &mpsc::Sender<GitLogEvent>,
    notifier: &crate::RepaintNotifier,
) {
    if cancel.is_cancelled() {
        return;
    }
    if fetch_upstream_bases {
        let bases = get_upstream_merge_bases(repo_root, cancel);
        if !bases.is_empty() && !cancel.is_cancelled() {
            let _ = tx.send(GitLogEvent::UpstreamBases(bases));
            notifier.request_repaint();
        }
    }
    if !cancel.is_cancelled() {
        let editability =
            compute_commit_editability_for_mode(repo_root, subdir, max_commits, mode, cancel);
        if !cancel.is_cancelled() {
            let _ = tx.send(GitLogEvent::Editability(editability));
            notifier.request_repaint();
        }
    }
}

const SCOPE_PENDING: u8 = 0;
const SCOPE_COVERED_BY_REMOTES: u8 = 1;
const SCOPE_FALLBACK: u8 = 2;

/// Runs the parallel-hybrid `LocalBranches` loader: a fast `HEAD`-only
/// `--not --remotes` preview runs concurrently with `for-each-ref` and the
/// single-walk multi-branch query so the current branch paints immediately
/// without repeating the deep remote walk per older branch. When
/// `derive_editability` is true and `--remotes` covers `@{u}`/`@{push}`,
/// `Editability` is computed directly from those records instead of spawning
/// redundant `--remotes` or `merge-base` walks.
#[allow(clippy::too_many_arguments)]
fn stream_local_branches(
    repo_root: &Path,
    subdir: Option<&Path>,
    max_commits: usize,
    head_sha: Option<&str>,
    derive_editability: bool,
    cancel: &LfsCancelToken,
    tx: &mpsc::Sender<GitLogEvent>,
    notifier: &crate::RepaintNotifier,
) -> Result<(), String> {
    let final_sent = Mutex::new(false);
    let scope_cancel = cancel.child_token();
    let preview_cancel = scope_cancel.child_token();
    let scope_state = AtomicU8::new(SCOPE_PENDING);
    let has_subdir = non_trivial_subdir(subdir).is_some();
    let has_head = head_sha.is_some();
    let derive_editability = derive_editability && has_head && !has_subdir;

    let (final_res, needs_fallback_editability) = thread::scope(|scope| {
        let (scope_handle, scope_rx) = if derive_editability {
            let (stx, srx) = mpsc::sync_channel(1);
            let scope_cancel_ref = &scope_cancel;
            let scope_state_ref = &scope_state;
            let handle = scope.spawn(move || {
                let inspected = inspect_local_branches_remote_scope(repo_root, scope_cancel_ref);
                match inspected {
                    Ok(s) if s.covered_by_remotes() => {
                        scope_state_ref.store(SCOPE_COVERED_BY_REMOTES, Ordering::Release);
                        let _ = stx.send(true);
                    }
                    other => {
                        scope_state_ref.store(SCOPE_FALLBACK, Ordering::Release);
                        let _ = stx.send(false);
                        let fetch_bases = match other {
                            Err(_) => true,
                            Ok(s) => s.has_local_upstream(),
                        };
                        emit_fallback_editability(
                            repo_root,
                            subdir,
                            max_commits,
                            GitLogMode::LocalBranches,
                            fetch_bases,
                            scope_cancel_ref,
                            tx,
                            notifier,
                        );
                    }
                }
            });
            (Some(handle), Some(srx))
        } else {
            (None, None)
        };

        let preview_handle = has_head.then(|| {
            scope.spawn(|| {
                let Some(sha) = head_sha else {
                    return;
                };
                if !should_spawn_head_preview(repo_root, &preview_cancel) {
                    return;
                }
                let Ok(Some(nodes)) = collect_local_branch_records(
                    repo_root,
                    subdir,
                    max_commits,
                    false,
                    true,
                    &preview_cancel,
                ) else {
                    return;
                };
                if preview_cancel.is_cancelled() {
                    return;
                }
                let items = build_local_branches_head_preview(&nodes, max_commits);
                if items.is_empty() {
                    return;
                }
                let preview_ed = (scope_state.load(Ordering::Acquire) == SCOPE_COVERED_BY_REMOTES)
                    .then(|| derive_editability_from_nodes(&nodes, sha, max_commits))
                    .flatten();
                let guard = final_sent.lock().unwrap_or_else(|e| e.into_inner());
                if !*guard && !preview_cancel.is_cancelled() {
                    if let Some(ed) = preview_ed {
                        let _ = tx.send(GitLogEvent::Editability(ed));
                    }
                    let _ = tx.send(GitLogEvent::LocalBranchesReplace {
                        items,
                        is_final: false,
                    });
                    notifier.request_repaint();
                }
            })
        });

        // Cancel sibling scope work on both `Err` and panic so an in-flight
        // log walk or fallback editability query stops promptly.
        struct CancelOnDrop<'a>(&'a LfsCancelToken, bool);
        impl Drop for CancelOnDrop<'_> {
            fn drop(&mut self) {
                if self.1 {
                    self.0.cancel();
                }
            }
        }
        let refs_handle = scope.spawn(|| {
            let mut cancel_guard = CancelOnDrop(&scope_cancel, true);
            let res = list_local_branch_tips(repo_root, has_head, &scope_cancel);
            if res.is_ok() {
                cancel_guard.1 = false;
            }
            res
        });

        let all_res = collect_local_branch_records(
            repo_root,
            subdir,
            max_commits,
            true,
            has_head,
            &scope_cancel,
        );
        if all_res.is_err() {
            scope_cancel.cancel();
        }
        let refs_res = refs_handle
            .join()
            .unwrap_or_else(|_| Err("local-branches ref worker panicked".into()));

        // Receive only the fast scope decision (not the fallback editability
        // walk) so final rows paint immediately while fallback editability runs.
        let derived_requested = scope_rx.and_then(|rx| rx.recv().ok()).unwrap_or(false);

        let (final_res, needs_fallback) = if cancel.is_cancelled() {
            (Ok(()), false)
        } else {
            match (all_res, refs_res) {
                (Ok(Some(nodes)), Ok(Some(tips))) => {
                    let items = group_local_branch_commits(&tips, &nodes, max_commits, has_subdir);
                    let derived_ed = if derived_requested {
                        let stable_head = head_sha.filter(|sha| {
                            tips.first().is_some_and(|t| t.is_head && t.sha == *sha)
                        });
                        stable_head
                            .and_then(|sha| derive_editability_from_nodes(&nodes, sha, max_commits))
                    } else {
                        None
                    };
                    let needs_fallback = derived_requested && derived_ed.is_none();
                    let mut guard = final_sent.lock().unwrap_or_else(|e| e.into_inner());
                    *guard = true;
                    if !cancel.is_cancelled() {
                        // Emit `Editability` before the final rows so non-HEAD
                        // commits never briefly render under preview editability.
                        // If fallback editability is required, reset to `Loading`
                        // so any earlier preview editability cannot linger.
                        if let Some(ed) = derived_ed {
                            let _ = tx.send(GitLogEvent::Editability(ed));
                        } else if needs_fallback {
                            let _ = tx.send(GitLogEvent::Editability(CommitEditability::Loading));
                        }
                        let _ = tx.send(GitLogEvent::LocalBranchesReplace {
                            items,
                            is_final: true,
                        });
                        notifier.request_repaint();
                    }
                    (Ok(()), needs_fallback)
                }
                (Err(err), _) | (_, Err(err)) => {
                    scope_cancel.cancel();
                    let mut guard = final_sent.lock().unwrap_or_else(|e| e.into_inner());
                    *guard = true;
                    (Err(err), false)
                }
                _ => (Ok(()), false),
            }
        };

        // Cancel only the speculative preview on normal completion so a
        // fallback editability walk inside `scope_handle` finishes cleanly.
        preview_cancel.cancel();
        if let Some(handle) = preview_handle {
            let _ = handle.join();
        }
        if let Some(handle) = scope_handle {
            let _ = handle.join();
        }
        (final_res, needs_fallback)
    });

    if needs_fallback_editability && !cancel.is_cancelled() {
        emit_fallback_editability(
            repo_root,
            subdir,
            max_commits,
            GitLogMode::LocalBranches,
            true,
            cancel,
            tx,
            notifier,
        );
    }
    final_res
}

enum LocalBranchRefLookup {
    Cancelled,
    Unavailable,
    Refs(HashMap<String, Vec<String>>),
}

/// Maps each commit SHA to local branch short names (`refs/heads/` stripped)
/// without sorting by committer date so git reads only refs, not commit objects.
fn list_local_branch_refs(repo_root: &Path, cancel: &LfsCancelToken) -> LocalBranchRefLookup {
    let mut cmd = git_command(repo_root);
    cmd.args(["for-each-ref", "--format=%(objectname)%00%(refname)", "refs/heads"]);
    let Ok(Some(output)) = run_cmd_output(&mut cmd, Some(cancel)) else {
        return if cancel.is_cancelled() {
            LocalBranchRefLookup::Cancelled
        } else {
            LocalBranchRefLookup::Unavailable
        };
    };
    if !output.status.success() {
        return LocalBranchRefLookup::Unavailable;
    }
    let mut by_sha: HashMap<String, Vec<String>> = HashMap::new();
    for line in output.stdout.split(|&b| b == b'\n') {
        let line = strip_trailing_line_endings(line);
        if line.is_empty() {
            continue;
        }
        let Some(sep) = line.iter().position(|&b| b == 0) else {
            continue;
        };
        let sha = String::from_utf8_lossy(&line[..sep]).into_owned();
        let full = String::from_utf8_lossy(&line[sep + 1..]);
        let short = full
            .strip_prefix("refs/heads/")
            .unwrap_or(full.as_ref())
            .to_owned();
        by_sha.entry(sha).or_default().push(short);
    }
    LocalBranchRefLookup::Refs(by_sha)
}

fn stream_git_log_items<T>(
    mut cmd: Command,
    delimiter: u8,
    cancel: &LfsCancelToken,
    notifier: &crate::RepaintNotifier,
    mut parse_record: impl FnMut(&[u8]) -> Option<T>,
    mut emit_batch: impl FnMut(Vec<T>) -> bool,
) -> Result<(), String> {
    if cancel.is_cancelled() {
        return Ok(());
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("GIT_TERMINAL_PROMPT", "0");
    configure_isolated_process_group(&mut cmd);

    let mut child = cmd
        .spawn()
        .map_err(|err| format!("Failed to invoke git log: {err}"))?;
    if !cancel.register_pid(child.id()) {
        let _ = child.kill();
        let _ = child.wait();
        return Ok(());
    }
    let Some(stdout) = child.stdout.take() else {
        cancel.terminate_and_clear(&mut child);
        return Err("Failed to capture git log stdout.".to_owned());
    };
    // Drain stderr concurrently with bounded teardown so git log can never block
    // on a full stderr pipe or hang if a grandchild inherits the descriptor.
    let stderr_collector = child
        .stderr
        .take()
        .and_then(|s| spawn_stderr_collector(s, SUBPROCESS_STDERR_CAP));

    let mut reader = BufReader::with_capacity(64 * 1024, stdout);
    let mut buf = Vec::with_capacity(512);
    let mut batch = Vec::with_capacity(STREAM_BATCH_SIZE);
    let mut sent_first_batch = false;
    let mut last_flush = Instant::now();

    loop {
        if cancel.is_cancelled() {
            cancel.terminate_and_clear(&mut child);
            let _ = finish_stderr(
                stderr_collector,
                SUBPROCESS_STDERR_CAP,
                SUBPROCESS_STDERR_DRAIN_WAIT,
            );
            return Ok(());
        }
        buf.clear();
        let n = match reader.read_until(delimiter, &mut buf) {
            Ok(n) => n,
            Err(err) => {
                cancel.terminate_and_clear(&mut child);
                let _ = finish_stderr(
                    stderr_collector,
                    SUBPROCESS_STDERR_CAP,
                    SUBPROCESS_STDERR_DRAIN_WAIT,
                );
                if cancel.is_cancelled() {
                    return Ok(());
                }
                return Err(format!("Failed reading git log output: {err}"));
            }
        };
        if n == 0 {
            break;
        }
        if buf.last() == Some(&delimiter) {
            buf.pop();
        }
        if let Some(item) = parse_record(&buf) {
            batch.push(item);
            let target_batch = if sent_first_batch {
                STREAM_BATCH_SIZE
            } else {
                FIRST_STREAM_BATCH
            };
            if batch.len() >= target_batch || last_flush.elapsed() >= STREAM_FLUSH_INTERVAL {
                let to_send = std::mem::replace(&mut batch, Vec::with_capacity(STREAM_BATCH_SIZE));
                if !emit_batch(to_send) {
                    cancel.terminate_and_clear(&mut child);
                    let _ = finish_stderr(
                        stderr_collector,
                        SUBPROCESS_STDERR_CAP,
                        SUBPROCESS_STDERR_DRAIN_WAIT,
                    );
                    return Ok(());
                }
                sent_first_batch = true;
                last_flush = Instant::now();
                notifier.request_repaint();
            }
        }
    }

    if !batch.is_empty() && !cancel.is_cancelled() {
        let _ = emit_batch(batch);
        notifier.request_repaint();
    }

    let status_res = wait_registered_child(cancel, &mut child);
    let err_bytes = finish_stderr(
        stderr_collector,
        SUBPROCESS_STDERR_CAP,
        SUBPROCESS_STDERR_DRAIN_WAIT,
    );
    let Some(status) = status_res.map_err(|err| format!("Failed waiting for git log: {err}"))?
    else {
        return Ok(());
    };
    if !status.success() && !cancel.is_cancelled() {
        let err_text = String::from_utf8_lossy(&err_bytes);
        return Err(format!("git log failed: {}", err_text.trim()));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn stream_commits(
    repo_root: &Path,
    subdir: Option<&Path>,
    max_commits: usize,
    mode: GitLogMode,
    head_sha: Option<&str>,
    cancel: &LfsCancelToken,
    tx: &mpsc::Sender<GitLogEvent>,
    notifier: &crate::RepaintNotifier,
) -> Result<(), String> {
    let empty_bases = HashSet::new();
    match mode {
        GitLogMode::Standard => {
            let cmd = build_git_log_command(repo_root, subdir, max_commits);
            stream_git_log_items(
                cmd,
                0,
                cancel,
                notifier,
                |buf| parse_git_log_record(buf, &empty_bases),
                |batch| tx.send(GitLogEvent::CommitsBatch(batch)).is_ok(),
            )
        }
        GitLogMode::LocalBranches => stream_local_branches(
            repo_root,
            subdir,
            max_commits,
            head_sha,
            false,
            cancel,
            tx,
            notifier,
        ),
        GitLogMode::Graph => {
            let local_refs = match list_local_branch_refs(repo_root, cancel) {
                LocalBranchRefLookup::Cancelled => return Ok(()),
                LocalBranchRefLookup::Unavailable => None,
                LocalBranchRefLookup::Refs(refs) => Some(refs),
            };
            let cmd = build_git_log_graph_command(repo_root, subdir, max_commits, head_sha.is_some());
            stream_git_log_items(
                cmd,
                b'\n',
                cancel,
                notifier,
                |buf| parse_git_log_graph_line(buf, &empty_bases, local_refs.as_ref()),
                |batch| tx.send(GitLogEvent::GraphBatch(batch)).is_ok(),
            )
        }
    }
}

pub fn spawn_git_log_preview(
    notifier: crate::RepaintNotifier,
    generation: u64,
    repo_root: PathBuf,
    row: GitLogRow,
    submodules: Vec<SubmoduleInfo>,
) -> GitLogTaskHandle<GitLogPreviewResult> {
    let (tx, rx) = mpsc::channel();
    let cancel = Arc::new(LfsCancelToken::new());
    let cancel_worker = Arc::clone(&cancel);
    let tx_err = tx.clone();
    let notifier_err = notifier.clone();
    if let Err(err) = thread::Builder::new()
        .name("contra-log-preview".into())
        .spawn(move || {
            if cancel_worker.is_cancelled() {
                return;
            }
            let text = load_row_preview(&repo_root, &row, &submodules, &cancel_worker);
            if !cancel_worker.is_cancelled() {
                let _ = tx.send(GitLogPreviewResult { generation, text });
                notifier.request_repaint();
            }
        })
    {
        let _ = tx_err.send(GitLogPreviewResult {
            generation,
            text: format!("Failed to spawn preview thread: {err}"),
        });
        notifier_err.request_repaint();
    }
    GitLogTaskHandle { rx, cancel }
}

#[cfg(test)]
pub fn load_git_log(repo_root: &Path, subdir: Option<&Path>) -> Result<GitLogData, String> {
    let cancel = LfsCancelToken::new();
    let has_head = has_head_commit_with_cancel(repo_root, Some(&cancel));

    let android_repo = crate::repo_top::find_android_repo_top(repo_root).ok();
    let main_dirty = is_repo_dirty(repo_root, has_head, &cancel);
    let parent_repo = get_parent_repo(repo_root, Some(&cancel));
    let submodules = load_submodules(repo_root, &cancel);
    let merge_bases = if has_head {
        get_upstream_merge_bases(repo_root, &cancel)
    } else {
        HashSet::new()
    };
    let commits = if has_head {
        load_commits(repo_root, subdir, &merge_bases, DEFAULT_MAX_COMMITS)?
    } else {
        Vec::new()
    };

    let mut rows = build_header_rows(android_repo, main_dirty, parent_repo, &submodules);
    let commit_count = commits.len();
    for commit in commits {
        rows.push(GitLogRow::Commit(Box::new(commit)));
    }

    Ok(GitLogData { rows, commit_count })
}

fn is_repo_dirty(repo_root: &Path, has_head: bool, cancel: &LfsCancelToken) -> bool {
    if cancel.is_cancelled() {
        return false;
    }
    if !has_head {
        let mut cmd = git_command(repo_root);
        cmd.args(["status", "--porcelain", "--ignore-submodules"]);
        return command_has_any_stdout_byte(&mut cmd, cancel);
    }
    // Use `git diff` (with `--no-ext-diff --no-textconv`) so files with stale index
    // stat metadata are content-checked instead of producing false-positive dirty results.
    let mut diff_cmd = git_command(repo_root);
    diff_cmd.args([
        "diff",
        "--no-ext-diff",
        "--no-textconv",
        "--quiet",
        "--ignore-submodules",
    ]);
    if run_cmd_status(&mut diff_cmd, Some(cancel))
        .ok()
        .flatten()
        .is_some_and(|s| !s.success())
    {
        return true;
    }
    if cancel.is_cancelled() {
        return false;
    }
    let mut cached_cmd = git_command(repo_root);
    cached_cmd.args([
        "diff-index",
        "--cached",
        "--quiet",
        "--ignore-submodules",
        "HEAD",
    ]);
    if run_cmd_status(&mut cached_cmd, Some(cancel))
        .ok()
        .flatten()
        .is_some_and(|s| !s.success())
    {
        return true;
    }
    // Short-circuit untracked check on the first output byte and kill the child
    // so repos with many untracked files don't enumerate all of them.
    let mut ls_cmd = git_command(repo_root);
    ls_cmd.args(["ls-files", "--others", "--exclude-standard"]);
    command_has_any_stdout_byte(&mut ls_cmd, cancel)
}

fn get_parent_repo(repo_root: &Path, cancel: Option<&LfsCancelToken>) -> Option<PathBuf> {
    let mut cmd = git_command(repo_root);
    cmd.args(["rev-parse", "--show-superproject-working-tree"]);
    let output = run_cmd_output(&mut cmd, cancel).ok()??;
    if !output.status.success() {
        return None;
    }
    let raw = strip_trailing_line_endings(&output.stdout);
    if raw.is_empty() {
        None
    } else {
        Some(bytes_to_path_buf(raw))
    }
}

fn load_submodules(repo_root: &Path, cancel: &LfsCancelToken) -> Vec<SubmoduleInfo> {
    if cancel.is_cancelled() {
        return Vec::new();
    }
    let rel_paths = get_submodule_paths_with_cancel(repo_root, Some(cancel));
    if rel_paths.is_empty() || cancel.is_cancelled() {
        return Vec::new();
    }
    let results = Mutex::new(Vec::with_capacity(rel_paths.len()));
    crate::tree_list::run_bounded_par_for_each(&rel_paths, "contra-log-sub", |rel_path| {
        if cancel.is_cancelled() {
            return;
        }
        let abs_path = repo_root.join(rel_path);
        let dirty = is_submodule_dirty(&abs_path, cancel);
        if cancel.is_cancelled() {
            return;
        }
        results
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(SubmoduleInfo {
                rel_path: rel_path.clone(),
                abs_path,
                dirty,
            });
    });
    if cancel.is_cancelled() {
        return Vec::new();
    }
    let mut infos = results.into_inner().unwrap_or_else(|e| e.into_inner());
    // Alphabetical (case-insensitive) order keeps the list predictable and lets
    // the submodule picker jump to entries by their first letter.
    infos.sort_by_cached_key(|s| {
        (
            s.rel_path.to_string_lossy().to_lowercase(),
            s.rel_path.clone(),
        )
    });
    infos
}

/// Returns the index of the first submodule whose relative path starts with
/// `ch` (case-insensitive), for type-ahead navigation in the submodule picker.
pub fn find_submodule_by_initial(submodules: &[SubmoduleInfo], ch: char) -> Option<usize> {
    let needle: Vec<char> = ch.to_lowercase().collect();
    submodules.iter().position(|s| {
        let path = s.rel_path.to_string_lossy();
        let mut chars = path.chars().flat_map(char::to_lowercase);
        needle.iter().all(|n| chars.next() == Some(*n))
    })
}

fn is_submodule_dirty(sub_abs: &Path, cancel: &LfsCancelToken) -> bool {
    let mut cmd = git_command(sub_abs);
    cmd.args(["status", "--porcelain"]);
    command_has_any_stdout_byte(&mut cmd, cancel)
}

fn get_upstream_merge_bases(repo_root: &Path, cancel: &LfsCancelToken) -> HashSet<String> {
    let mut cmd = git_command(repo_root);
    cmd.args(["merge-base", "HEAD", "@{u}"]);
    let Ok(Some(output)) = run_cmd_output(&mut cmd, Some(cancel)) else {
        return HashSet::new();
    };
    if !output.status.success() {
        return HashSet::new();
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
fn load_commits(
    repo_root: &Path,
    subdir: Option<&Path>,
    merge_bases: &HashSet<String>,
    max_commits: usize,
) -> Result<Vec<GitLogCommit>, String> {
    let mut cmd = build_git_log_command(repo_root, subdir, max_commits);
    let output = cmd
        .output()
        .map_err(|err| format!("Failed to invoke git log: {err}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("git log failed: {}", stderr.trim()));
    }
    Ok(parse_git_log_output(&output.stdout, merge_bases))
}

fn parse_git_log_record(record: &[u8], merge_bases: &HashSet<String>) -> Option<GitLogCommit> {
    if record.is_empty() {
        return None;
    }
    let text = String::from_utf8_lossy(record);
    let mut fields = text.splitn(6, '\x1f');
    let full_hash = fields.next()?.trim().to_owned();
    if full_hash.is_empty() {
        return None;
    }
    let short_hash = fields.next()?.trim().to_owned();
    let date = fields.next()?.trim().to_owned();
    let author_email = fields.next()?.trim().to_owned();
    let decorations = fields.next()?;
    let subject = fields
        .next()
        .unwrap_or("")
        .trim_end_matches(&['\r', '\n'][..])
        .to_owned();
    let is_upstream_base = merge_bases.contains(&full_hash);
    let branches = parse_decorations(decorations);
    Some(GitLogCommit {
        full_hash,
        short_hash,
        date,
        author_email,
        branches,
        is_upstream_base,
        subject,
        graph_display: None,
        occurrence: 0,
    })
}

/// Parses a single line emitted by [`build_git_log_graph_command`].
/// Lines without `\x00` are pure graph connectors (`|\`, `|/`, etc.); commit lines
/// preserve git's ANSI graph prefix and `%C(auto)%d` ref decorations while populating
/// full commit fields cleanly from NUL-delimited fields. Short `%D` decorations are
/// parsed and classified against `local_refs` (keyed by commit SHA) so local branches
/// containing `/` or sharing a `remote/branch` name on a different commit are
/// classified accurately, and bare pseudo-decorations (`grafted`, `ORIG_HEAD`) are
/// kept as [`GitLogBranchKind::Other`].
pub(crate) fn parse_git_log_graph_line(
    raw: &[u8],
    merge_bases: &HashSet<String>,
    local_refs: Option<&HashMap<String, Vec<String>>>,
) -> Option<GitLogGraphLine> {
    let trimmed = strip_trailing_line_endings(raw);
    if trimmed.is_empty() {
        return None;
    }
    let text = String::from_utf8_lossy(trimmed);
    if !text.contains('\x00') {
        return Some(GitLogGraphLine::Connector(text.into_owned()));
    }
    let mut fields = text.splitn(8, '\x00');
    let graph_prefix = fields.next()?;
    let full_hash = fields.next()?.trim().to_owned();
    if full_hash.is_empty() {
        return Some(GitLogGraphLine::Connector(text.into_owned()));
    }
    let short_hash = fields.next()?.trim().to_owned();
    let date = fields.next()?.trim().to_owned();
    let author_email = fields.next()?.trim().to_owned();
    let styled_decorations = fields.next()?.to_owned();
    let raw_decorations = fields.next()?;
    let subject = fields.next().unwrap_or("").to_owned();
    let is_upstream_base = merge_bases.contains(&full_hash);
    // Pass `strip_ref_prefixes = false` because `--decorate=short` already
    // stripped one leading `refs/heads/` or `refs/remotes/`; stripping again
    // would corrupt branches literally named `refs/heads/...` or `refs/remotes/...`.
    let mut branches = parse_decorations_inner(raw_decorations, false);
    for branch in &mut branches {
        branch.kind = classify_short_decoration(&full_hash, &branch.name, local_refs);
    }
    Some(GitLogGraphLine::Commit(GitLogCommit {
        full_hash,
        short_hash,
        date,
        author_email,
        branches,
        is_upstream_base,
        subject,
        graph_display: Some(Box::new(GitLogGraphDisplay {
            graph_prefix: graph_prefix.to_owned(),
            styled_decorations,
        })),
        occurrence: 0,
    }))
}

fn is_pseudo_decoration(name: &str) -> bool {
    matches!(
        name,
        "HEAD"
            | "grafted"
            | "replaced"
            | "ORIG_HEAD"
            | "FETCH_HEAD"
            | "MERGE_HEAD"
            | "CHERRY_PICK_HEAD"
            | "REVERT_HEAD"
            | "BISECT_HEAD"
            | "REBASE_HEAD"
            | "AUTO_MERGE"
    ) || name.starts_with("refs/")
}

fn classify_short_decoration(
    commit_hash: &str,
    name: &str,
    local_refs: Option<&HashMap<String, Vec<String>>>,
) -> GitLogBranchKind {
    if let Some(by_sha) = local_refs {
        if by_sha
            .get(commit_hash)
            .is_some_and(|names| names.iter().any(|n| n == name))
        {
            return GitLogBranchKind::Local;
        }
        if is_pseudo_decoration(name) || !name.contains('/') {
            return GitLogBranchKind::Other;
        }
        GitLogBranchKind::Remote
    } else if is_pseudo_decoration(name) {
        GitLogBranchKind::Other
    } else if name.contains('/') {
        GitLogBranchKind::Remote
    } else {
        GitLogBranchKind::Local
    }
}

/// Parses NUL-delimited `git log` records formatted with `%x1f` field separators.
#[cfg(test)]
pub fn parse_git_log_output(stdout: &[u8], merge_bases: &HashSet<String>) -> Vec<GitLogCommit> {
    stdout
        .split(|&b| b == 0)
        .filter_map(|record| parse_git_log_record(record, merge_bases))
        .collect()
}

fn parse_decoration_ref(raw: &str, strip_ref_prefixes: bool) -> Option<GitLogBranch> {
    let item = raw.trim();
    if item.is_empty() {
        return None;
    }
    if strip_ref_prefixes {
        if let Some(local) = item.strip_prefix("refs/heads/") {
            return (!local.is_empty()).then(|| GitLogBranch {
                name: local.to_owned(),
                kind: GitLogBranchKind::Local,
            });
        }
        if let Some(remote) = item.strip_prefix("refs/remotes/") {
            return (!remote.is_empty()).then(|| GitLogBranch {
                name: remote.to_owned(),
                kind: GitLogBranchKind::Remote,
            });
        }
    }
    Some(GitLogBranch {
        name: item.to_owned(),
        kind: GitLogBranchKind::Other,
    })
}

/// Parses `%D` ref decorations emitted with `--decorate=full`: skips tags
/// (`tag: ...`), strips `refs/heads/` and `refs/remotes/` (classifying each
/// entry so the UI can color remote refs red and exclude pseudo-decorations
/// such as `grafted` or `refs/stash` from clipboard copy), splits
/// `HEAD -> branch` into `branch` (keeping non-HEAD left sides if any), and
/// deduplicates while preserving order.
pub fn parse_decorations(deco: &str) -> Vec<GitLogBranch> {
    parse_decorations_inner(deco, true)
}

fn parse_decorations_inner(deco: &str, strip_ref_prefixes: bool) -> Vec<GitLogBranch> {
    let mut branches = Vec::new();
    let mut push_unique = |raw: &str| {
        if let Some(branch) = parse_decoration_ref(raw, strip_ref_prefixes) {
            if !branches.contains(&branch) {
                branches.push(branch);
            }
        }
    };
    // Git forbids spaces in ref names and always joins `%D` entries with `", "`
    // and symref arrows with `" -> "`, so matching with spaces preserves valid
    // ref names containing `,`, `->`, or `tag:`.
    for raw_item in deco.split(", ") {
        let item = raw_item.trim();
        if item.is_empty() || item.starts_with("tag: ") {
            continue;
        }
        if let Some((left, right)) = item.split_once(" -> ") {
            let left = left.trim();
            let right = right.trim();
            if left != "HEAD" {
                push_unique(left);
            }
            push_unique(right);
        } else {
            push_unique(item);
        }
    }
    branches
}

fn commit_has_parent(
    repo_root: &Path,
    commit_hash: &str,
    cancel: Option<&LfsCancelToken>,
) -> Result<bool, String> {
    let mut cmd = git_command(repo_root);
    cmd.args(["rev-list", "--parents", "-n", "1", commit_hash, "--"]);
    let Some(output) = run_cmd_output(&mut cmd, cancel)
        .map_err(|err| format!("Failed to inspect commit parents: {err}"))?
    else {
        return Err("Cancelled.".into());
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "Failed to inspect commit parents: {}",
            stderr.trim()
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let line = stdout.lines().next().unwrap_or("").trim();
    if line.is_empty() {
        return Err(format!("Could not resolve commit '{commit_hash}'."));
    }
    Ok(line.split_whitespace().count() >= 2)
}

fn is_ancestor(
    repo_root: &Path,
    ancestor: &str,
    descendant: &str,
    cancel: Option<&LfsCancelToken>,
) -> bool {
    let mut cmd = git_command(repo_root);
    cmd.args(["merge-base", "--is-ancestor", ancestor, descendant]);
    run_cmd_status(&mut cmd, cancel)
        .ok()
        .flatten()
        .is_some_and(|s| s.success())
}

fn order_commits_chronologically(
    repo_root: &Path,
    a: &str,
    b: &str,
    cancel: Option<&LfsCancelToken>,
) -> Result<(String, String), String> {
    // Prefer ancestry checks so commits with identical timestamps (e.g. after rebase)
    // always order oldest..newest regardless of which commit was marked as base.
    if is_ancestor(repo_root, a, b, cancel) {
        return Ok((a.to_owned(), b.to_owned()));
    }
    if is_ancestor(repo_root, b, a, cancel) {
        return Ok((b.to_owned(), a.to_owned()));
    }
    let mut cmd = git_command(repo_root);
    cmd.args([
        "log",
        "--no-walk",
        "--no-show-signature",
        "--date-order",
        "--reverse",
        "--format=%H",
        a,
        b,
        "--",
    ]);
    let Some(output) = run_cmd_output(&mut cmd, cancel)
        .map_err(|err| format!("Failed to order commits: {err}"))?
    else {
        return Err("Cancelled.".into());
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("Failed to order commits: {}", stderr.trim()));
    }
    let ordered: Vec<String> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_owned)
        .collect();
    match ordered.as_slice() {
        [oldest, newest, ..] => Ok((oldest.clone(), newest.clone())),
        [single] => Ok((single.clone(), single.clone())),
        [] => Err("Could not resolve selected commits.".into()),
    }
}

/// Builds a `GitDiffRequest` for `[All submodules]`.
pub fn build_all_submodules_diff_request(repo_root: &Path) -> GitDiffRequest {
    GitDiffRequest {
        repo_root: repo_root.to_path_buf(),
        left: GitSide::Tree {
            rev: "HEAD".into(),
            label: "HEAD".into(),
        },
        right: GitSide::Worktree,
        mode: GitDiffMode::AllSubmodules {
            no_rename_detection: false,
        },
    }
}

/// Builds a `GitDiffRequest` for either a single target or an inclusive two-target
/// range (matching `git-meld-history`).
#[cfg(test)]
pub fn build_diff_request_for_targets(
    repo_root: &Path,
    base: Option<&DiffTarget>,
    current: &DiffTarget,
) -> Result<GitDiffRequest, String> {
    build_diff_request_for_targets_with_cancel(repo_root, base, current, None)
}

fn build_diff_request_for_targets_with_cancel(
    repo_root: &Path,
    base: Option<&DiffTarget>,
    current: &DiffTarget,
    cancel: Option<&LfsCancelToken>,
) -> Result<GitDiffRequest, String> {
    if cancel.is_some_and(LfsCancelToken::is_cancelled) {
        return Err("Cancelled.".into());
    }
    let effective_base = base.filter(|b| *b != current);
    match (effective_base, current) {
        (None, DiffTarget::LocalChanges) => Ok(GitDiffRequest::status(repo_root.to_path_buf())),
        (None, DiffTarget::Commit { full_hash, .. }) => {
            let range = if commit_has_parent(repo_root, full_hash, cancel)? {
                format!("{full_hash}^..{full_hash}")
            } else {
                format!("{EMPTY_TREE_SHA}..{full_hash}")
            };
            if cancel.is_some_and(LfsCancelToken::is_cancelled) {
                return Err("Cancelled.".into());
            }
            GitDiffRequest::from_diff_cli_with_cancel(
                repo_root.to_path_buf(),
                vec![OsString::from(range)],
                false,
                false,
                false,
                cancel,
            )
        }
        (Some(DiffTarget::LocalChanges), DiffTarget::Commit { full_hash, .. })
        | (Some(DiffTarget::Commit { full_hash, .. }), DiffTarget::LocalChanges) => {
            let left_rev = if commit_has_parent(repo_root, full_hash, cancel)? {
                format!("{full_hash}^")
            } else {
                EMPTY_TREE_SHA.to_owned()
            };
            if cancel.is_some_and(LfsCancelToken::is_cancelled) {
                return Err("Cancelled.".into());
            }
            GitDiffRequest::from_diff_cli_with_cancel(
                repo_root.to_path_buf(),
                vec![OsString::from(left_rev)],
                true,
                false,
                false,
                cancel,
            )
        }
        (
            Some(DiffTarget::Commit { full_hash: a, .. }),
            DiffTarget::Commit { full_hash: b, .. },
        ) => {
            let (oldest, newest) = order_commits_chronologically(repo_root, a, b, cancel)?;
            let range = if commit_has_parent(repo_root, &oldest, cancel)? {
                format!("{oldest}^..{newest}")
            } else {
                format!("{EMPTY_TREE_SHA}..{newest}")
            };
            if cancel.is_some_and(LfsCancelToken::is_cancelled) {
                return Err("Cancelled.".into());
            }
            GitDiffRequest::from_diff_cli_with_cancel(
                repo_root.to_path_buf(),
                vec![OsString::from(range)],
                false,
                false,
                false,
                cancel,
            )
        }
        (Some(DiffTarget::LocalChanges), DiffTarget::LocalChanges) => {
            Ok(GitDiffRequest::status(repo_root.to_path_buf()))
        }
    }
}

/// Resolves a diff request off the UI thread so activating a commit or range does
/// not block rendering on synchronous `git` ancestry and revision lookups.
pub fn spawn_build_diff_request(
    notifier: crate::RepaintNotifier,
    repo_root: PathBuf,
    base: Option<DiffTarget>,
    current: DiffTarget,
) -> GitLogTaskHandle<Result<GitDiffRequest, String>> {
    let (tx, rx) = mpsc::channel();
    let cancel = Arc::new(LfsCancelToken::new());
    let cancel_worker = Arc::clone(&cancel);
    let _ = thread::Builder::new()
        .name("contra-diff-req".into())
        .spawn(move || {
            if cancel_worker.is_cancelled() {
                return;
            }
            let result = build_diff_request_for_targets_with_cancel(
                &repo_root,
                base.as_ref(),
                &current,
                Some(cancel_worker.as_ref()),
            );
            if !cancel_worker.is_cancelled() {
                let _ = tx.send(result);
                notifier.request_repaint();
            }
        });
    GitLogTaskHandle { rx, cancel }
}

fn is_ancestor_checked(
    repo_root: &Path,
    ancestor: &str,
    descendant: &str,
    cancel: Option<&LfsCancelToken>,
) -> Result<bool, String> {
    let mut cmd = git_command(repo_root);
    cmd.args(["merge-base", "--is-ancestor", ancestor, descendant]);
    let Some(status) = run_cmd_status(&mut cmd, cancel)
        .map_err(|err| format!("Failed to invoke git merge-base: {err}"))?
    else {
        return Err("Cancelled.".into());
    };
    if status.success() {
        Ok(true)
    } else if status.code() == Some(1) {
        Ok(false)
    } else {
        Err(format!(
            "git merge-base --is-ancestor failed against {descendant} ({}).",
            format_exit_status(status)
        ))
    }
}

fn rev_exists(
    repo_root: &Path,
    rev: &str,
    cancel: Option<&LfsCancelToken>,
) -> Result<bool, String> {
    let mut cmd = git_command(repo_root);
    cmd.args(["rev-parse", "--verify", "--quiet", "--end-of-options", rev]);
    let Some(output) = run_cmd_output(&mut cmd, cancel)
        .map_err(|err| format!("Failed to inspect revision '{rev}': {err}"))?
    else {
        return Err("Cancelled.".into());
    };
    if output.status.success() {
        return Ok(true);
    }
    if output.status.code() == Some(1)
        && output.stderr.iter().all(|b| b.is_ascii_whitespace())
    {
        return Ok(false);
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let detail = stderr.trim();
    if detail.is_empty() {
        Err(format!(
            "Failed to inspect revision '{rev}' ({}).",
            format_exit_status(output.status)
        ))
    } else {
        Err(format!("Failed to inspect revision '{rev}': {detail}"))
    }
}

/// Checks whether `commit_hash` is already reachable from any remote branch:
/// tests `@{u}`, `@{push}`, and all remote-tracking refs (`refs/remotes/*`) so
/// shared history on `origin/main` or other remote branches is protected even on
/// tracked feature branches, newly created branches, or detached `HEAD` submodules.
/// Fails closed (`Err`) if `git` returns an unexpected error status.
#[cfg(test)]
pub fn check_commit_on_remote(repo_root: &Path, commit_hash: &str) -> Result<bool, String> {
    check_commit_on_remote_with_cancel(repo_root, commit_hash, None)
}

fn check_commit_on_remote_with_cancel(
    repo_root: &Path,
    commit_hash: &str,
    cancel: Option<&LfsCancelToken>,
) -> Result<bool, String> {
    if rev_exists(repo_root, "@{u}", cancel)?
        && is_ancestor_checked(repo_root, commit_hash, "@{u}", cancel)?
    {
        return Ok(true);
    }
    if rev_exists(repo_root, "@{push}", cancel)?
        && is_ancestor_checked(repo_root, commit_hash, "@{push}", cancel)?
    {
        return Ok(true);
    }
    let mut cmd = git_command(repo_root);
    cmd.args(["rev-list", "-n", "1", commit_hash, "--not", "--remotes", "--"]);
    let Some(output) = run_cmd_output(&mut cmd, cancel)
        .map_err(|err| format!("Failed to check remote reachability: {err}"))?
    else {
        return Err("Cancelled.".into());
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "Failed to check remote reachability: {}",
            stderr.trim()
        ));
    }
    // Empty stdout means `commit_hash` was excluded by `--not --remotes`,
    // so at least one remote-tracking ref already contains it.
    Ok(output.stdout.iter().all(|b| b.is_ascii_whitespace()))
}

/// Convenience wrapper around `check_commit_on_remote` that fails closed (`true`) on error.
#[cfg(test)]
pub fn is_commit_on_remote(repo_root: &Path, commit_hash: &str) -> bool {
    check_commit_on_remote(repo_root, commit_hash).unwrap_or(true)
}

fn has_any_remote_ref(repo_root: &Path, cancel: Option<&LfsCancelToken>) -> Result<bool, String> {
    let mut cmd = git_command(repo_root);
    cmd.args([
        "for-each-ref",
        "--count=1",
        "--format=%(objectname)",
        "refs/remotes",
    ]);
    let Some(output) = run_cmd_output(&mut cmd, cancel)
        .map_err(|err| format!("Failed to inspect remote refs: {err}"))?
    else {
        return Err("Cancelled.".into());
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("Failed to inspect remote refs: {}", stderr.trim()));
    }
    Ok(!output.stdout.iter().all(|b| b.is_ascii_whitespace()))
}

fn append_remote_stop_args(
    cmd: &mut Command,
    has_remote_refs: bool,
    has_upstream: bool,
    has_push: bool,
) {
    cmd.arg("--not");
    if has_remote_refs {
        cmd.arg("--remotes");
    }
    if has_upstream {
        cmd.arg("@{u}");
    }
    if has_push {
        cmd.arg("@{push}");
    }
}

fn for_each_rev_list_line(
    cmd: &mut Command,
    cancel: &LfsCancelToken,
    mut on_line: impl FnMut(&str) -> std::ops::ControlFlow<()>,
) -> Result<bool, String> {
    if cancel.is_cancelled() {
        return Err("Cancelled.".into());
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .env("GIT_TERMINAL_PROMPT", "0");
    configure_isolated_process_group(cmd);
    let mut child = cmd
        .spawn()
        .map_err(|err| format!("Failed to invoke git rev-list: {err}"))?;
    if !cancel.register_pid(child.id()) {
        let _ = child.kill();
        let _ = child.wait();
        return Err("Cancelled.".into());
    }
    let Some(stdout) = child.stdout.take() else {
        cancel.terminate_and_clear(&mut child);
        return Err("Failed to capture git rev-list stdout.".into());
    };
    let mut reader = BufReader::with_capacity(32 * 1024, stdout);
    let mut line = String::new();
    let mut stopped_early = false;
    loop {
        if cancel.is_cancelled() {
            cancel.terminate_and_clear(&mut child);
            return Err("Cancelled.".into());
        }
        line.clear();
        let n = match reader.read_line(&mut line) {
            Ok(n) => n,
            Err(err) => {
                cancel.terminate_and_clear(&mut child);
                if cancel.is_cancelled() {
                    return Err("Cancelled.".into());
                }
                return Err(format!("Failed reading git rev-list output: {err}"));
            }
        };
        if n == 0 {
            break;
        }
        if matches!(on_line(&line), std::ops::ControlFlow::Break(())) {
            stopped_early = true;
            break;
        }
    }
    if stopped_early {
        cancel.terminate_and_clear(&mut child);
        if cancel.is_cancelled() {
            return Err("Cancelled.".into());
        }
    } else {
        let Some(status) = wait_registered_child(cancel, &mut child)
            .map_err(|err| format!("Failed waiting for git rev-list: {err}"))?
        else {
            return Err("Cancelled.".into());
        };
        if !status.success() {
            return Err(format!("git rev-list failed with status {status}"));
        }
    }
    Ok(stopped_early)
}

fn collect_rev_list_hashes(
    cmd: &mut Command,
    cancel: &LfsCancelToken,
) -> Result<HashSet<String>, String> {
    let mut hashes = HashSet::new();
    for_each_rev_list_line(cmd, cancel, |line| {
        let hash = line.trim();
        if !hash.is_empty() {
            hashes.insert(hash.to_owned());
        }
        std::ops::ControlFlow::Continue(())
    })?;
    Ok(hashes)
}

fn non_trivial_subdir(subdir: Option<&Path>) -> Option<&Path> {
    subdir.filter(|sub| !sub.as_os_str().is_empty() && *sub != Path::new("."))
}

fn build_not_on_head_cmd(
    repo_root: &Path,
    probe_limit: usize,
    exclude_remotes: bool,
    subdir: Option<&Path>,
) -> Command {
    let mut cmd = if subdir.is_some() {
        git_literal_command(repo_root)
    } else {
        git_command(repo_root)
    };
    cmd.arg("rev-list");
    // `--topo-order` aligns truncation with `git log --graph`; `LocalBranches`
    // only displays unpushed commits, so excluding `--remotes` without sorting
    // avoids walking thousands of diverged remote commits when `HEAD` is old.
    if !exclude_remotes {
        cmd.arg("--topo-order");
    }
    cmd.args(["-n", &probe_limit.to_string(), "--branches", "--not", "HEAD"]);
    if exclude_remotes {
        cmd.arg("--remotes");
    }
    cmd.arg("--");
    if let Some(sub) = subdir {
        cmd.arg(sub);
    }
    cmd
}

/// Collects commits on local branches that are not reachable from `HEAD`,
/// returning `(hashes, truncated)`.
fn collect_bounded_not_on_head(
    repo_root: &Path,
    subdir: Option<&Path>,
    max_commits: usize,
    exclude_remotes: bool,
    cancel: &LfsCancelToken,
) -> Result<(HashSet<String>, bool), String> {
    let probe_limit = max_commits.saturating_add(1);
    let mut cmd = build_not_on_head_cmd(repo_root, probe_limit, exclude_remotes, None);
    let hashes = collect_rev_list_hashes(&mut cmd, cancel)?;
    if hashes.len() <= max_commits {
        return Ok((hashes, false));
    }
    if let Some(sub) = non_trivial_subdir(subdir) {
        let mut sub_cmd =
            build_not_on_head_cmd(repo_root, probe_limit, exclude_remotes, Some(sub));
        let sub_hashes = collect_rev_list_hashes(&mut sub_cmd, cancel)?;
        let truncated = sub_hashes.len() > max_commits;
        return Ok((sub_hashes, truncated));
    }
    Ok((hashes, true))
}

/// Builds an explicit `HEAD` allowlist when a local-only linear repo in Graph
/// mode has more than `max_commits` non-HEAD commits across other branches, so
/// untracked non-HEAD commits fail closed instead of appearing editable.
fn compute_bounded_linear_head_editability(
    repo_root: &Path,
    subdir: Option<&Path>,
    max_commits: usize,
    not_on_head: HashSet<String>,
    cancel: &LfsCancelToken,
) -> Result<CommitEditability, String> {
    let has_subdir = non_trivial_subdir(subdir).is_some();
    let limit = if has_subdir {
        max_commits.max(MAX_SUBDIR_EDITABILITY_COMMITS)
    } else {
        max_commits
    };
    let query_limit = limit.saturating_add(1);
    let mut head_cmd = git_command(repo_root);
    head_cmd.args([
        "rev-list",
        "--first-parent",
        "-n",
        &query_limit.to_string(),
        "HEAD",
        "--",
    ]);
    let hashes = collect_rev_list_hashes(&mut head_cmd, cancel)?;
    if hashes.len() > limit {
        if has_subdir {
            return Ok(CommitEditability::Unknown);
        }
        return Ok(CommitEditability::Graph {
            editable: Some(hashes),
            not_on_head,
            unpushed_head: None,
            head_fallback: CommitEditBlockReason::Unknown,
        });
    }
    Ok(CommitEditability::Partitioned {
        editable: hashes,
        other_reason: CommitEditBlockReason::NotOnHead,
    })
}

fn compute_local_only_editability(
    repo_root: &Path,
    subdir: Option<&Path>,
    max_commits: usize,
    cancel: &LfsCancelToken,
) -> Result<CommitEditability, String> {
    // Any merge reachable from HEAD must lie on or behind the first merge on HEAD's
    // first-parent chain, so checking `--first-parent --merges --max-count=1` suffices.
    let mut merge_cmd = git_command(repo_root);
    merge_cmd.args(["rev-list", "--first-parent", "--merges", "--max-count=1", "HEAD", "--"]);
    let merges = collect_rev_list_hashes(&mut merge_cmd, cancel)?;
    let Some(first_merge) = merges.into_iter().next() else {
        return Ok(CommitEditability::AllEditable);
    };
    let head_hash = resolve_head_hash(repo_root, Some(cancel))
        .ok_or_else(|| "Failed to resolve HEAD.".to_owned())?;
    let editable = if first_merge == head_hash {
        // Amending/injecting HEAD uses `git commit --amend`, which supports merge HEADs.
        HashSet::from([head_hash])
    } else {
        let range = format!("{first_merge}..HEAD");
        let has_subdir = non_trivial_subdir(subdir).is_some();
        let limit = if has_subdir {
            max_commits.max(MAX_SUBDIR_EDITABILITY_COMMITS)
        } else {
            max_commits
        };
        let query_limit = if has_subdir {
            limit.saturating_add(1)
        } else {
            limit
        };
        let mut linear_cmd = git_command(repo_root);
        linear_cmd.args([
            "rev-list",
            "--first-parent",
            "-n",
            &query_limit.to_string(),
            &range,
            "--",
        ]);
        let hashes = collect_rev_list_hashes(&mut linear_cmd, cancel)?;
        if has_subdir && hashes.len() > limit {
            return Ok(CommitEditability::Unknown);
        }
        hashes
    };
    Ok(CommitEditability::Partitioned {
        editable,
        other_reason: CommitEditBlockReason::MergeInRebaseRange,
    })
}

fn compute_remote_aware_editability(
    repo_root: &Path,
    subdir: Option<&Path>,
    max_commits: usize,
    has_remote_refs: bool,
    has_upstream: bool,
    has_push: bool,
    cancel: &LfsCancelToken,
) -> Result<CommitEditability, String> {
    let subdir_filter = non_trivial_subdir(subdir);
    let limit = if subdir_filter.is_some() {
        max_commits.max(MAX_SUBDIR_EDITABILITY_COMMITS)
    } else {
        max_commits
    };
    let query_limit = if subdir_filter.is_some() {
        limit.saturating_add(1)
    } else {
        limit
    };
    let mut cmd = git_command(repo_root);
    cmd.args([
        "rev-list",
        "--first-parent",
        "--parents",
        "-n",
        &query_limit.to_string(),
        "HEAD",
    ]);
    append_remote_stop_args(&mut cmd, has_remote_refs, has_upstream, has_push);
    cmd.arg("--");

    let mut editable = HashSet::new();
    let mut seen = 0usize;
    let hit_merge = for_each_rev_list_line(&mut cmd, cancel, |line| {
        let mut parts = line.split_whitespace();
        let Some(hash) = parts.next() else {
            return std::ops::ControlFlow::Continue(());
        };
        let parent_count = parts.count();
        if seen == 0 {
            // HEAD is editable via `git commit --amend` even when HEAD itself is a merge,
            // but no ancestor of a merge HEAD can be rebased without crossing that merge.
            editable.insert(hash.to_owned());
            if parent_count >= 2 {
                return std::ops::ControlFlow::Break(());
            }
        } else {
            if parent_count >= 2 {
                return std::ops::ControlFlow::Break(());
            }
            editable.insert(hash.to_owned());
        }
        seen += 1;
        std::ops::ControlFlow::Continue(())
    })?;

    if !hit_merge {
        if subdir_filter.is_some() && seen > limit {
            return Ok(CommitEditability::Unknown);
        }
        // Without any local merge commit on the first-parent chain, the unpushed subgraph
        // is strictly linear, so every commit outside `editable` is already on remote.
        return Ok(CommitEditability::Partitioned {
            editable,
            other_reason: CommitEditBlockReason::OnRemote,
        });
    }

    // Distinguish merge-blocked local commits from commits already pushed to remote.
    let probe_limit = max_commits.saturating_add(1);
    let mut unpushed_cmd = git_command(repo_root);
    unpushed_cmd.args(["rev-list", "-n", &probe_limit.to_string(), "HEAD"]);
    append_remote_stop_args(&mut unpushed_cmd, has_remote_refs, has_upstream, has_push);
    unpushed_cmd.arg("--");
    let mut unpushed = collect_rev_list_hashes(&mut unpushed_cmd, cancel)?;
    if unpushed.len() > max_commits {
        if let Some(sub) = subdir_filter {
            let mut sub_cmd = git_literal_command(repo_root);
            sub_cmd.args(["rev-list", "-n", &max_commits.to_string(), "HEAD"]);
            append_remote_stop_args(&mut sub_cmd, has_remote_refs, has_upstream, has_push);
            sub_cmd.arg("--").arg(sub);
            unpushed = collect_rev_list_hashes(&mut sub_cmd, cancel)?;
        }
    }
    Ok(CommitEditability::Mixed { editable, unpushed })
}

fn try_compute_commit_editability(
    repo_root: &Path,
    subdir: Option<&Path>,
    max_commits: usize,
    mode: GitLogMode,
    cancel: &LfsCancelToken,
) -> Result<CommitEditability, String> {
    if cancel.is_cancelled() {
        return Err("Cancelled.".into());
    }
    // Check whether remote refs exist up front in `LocalBranches` so
    // `collect_bounded_not_on_head` can stop at `--remotes` without walking
    // diverged remote history between `HEAD` and other branches.
    let prechecked_remote_refs = if mode == GitLogMode::LocalBranches {
        Some(has_any_remote_ref(repo_root, Some(cancel))?)
    } else {
        None
    };
    let exclude_remotes = prechecked_remote_refs.unwrap_or(false);

    // In multi-branch modes, collect non-HEAD local-branch commits concurrently with
    // HEAD's remote/merge editability walk so large repos don't pay both latencies sequentially.
    let (head_ed, not_on_head_res) = thread::scope(|scope| {
        let not_on_head_handle = mode.shows_all_local_branches().then(|| {
            scope.spawn(|| {
                collect_bounded_not_on_head(repo_root, subdir, max_commits, exclude_remotes, cancel)
            })
        });
        let head_ed = (|| {
            let has_upstream = rev_exists(repo_root, "@{u}", Some(cancel))?;
            let has_push = rev_exists(repo_root, "@{push}", Some(cancel))?;
            let has_remote_refs = match prechecked_remote_refs {
                Some(has) => has,
                None => has_any_remote_ref(repo_root, Some(cancel))?,
            };
            if !has_upstream && !has_push && !has_remote_refs {
                compute_local_only_editability(repo_root, subdir, max_commits, cancel)
            } else {
                compute_remote_aware_editability(
                    repo_root,
                    subdir,
                    max_commits,
                    has_remote_refs,
                    has_upstream,
                    has_push,
                    cancel,
                )
            }
        })();
        let not_on_head_res = not_on_head_handle.map(|h| {
            h.join()
                .unwrap_or_else(|_| Err("not-on-head editability worker panicked".into()))
        });
        (head_ed, not_on_head_res)
    });

    let head_ed = head_ed?;
    let Some(not_on_head_res) = not_on_head_res else {
        return Ok(head_ed);
    };
    let (not_on_head, truncated) = not_on_head_res?;
    match head_ed {
        CommitEditability::AllEditable => {
            if !truncated {
                return Ok(CommitEditability::Graph {
                    editable: None,
                    not_on_head,
                    unpushed_head: None,
                    head_fallback: CommitEditBlockReason::NotOnHead,
                });
            }
            compute_bounded_linear_head_editability(
                repo_root,
                subdir,
                max_commits,
                not_on_head,
                cancel,
            )
        }
        CommitEditability::Partitioned {
            editable,
            other_reason,
        } => Ok(CommitEditability::Graph {
            editable: Some(editable),
            not_on_head,
            unpushed_head: None,
            head_fallback: other_reason,
        }),
        CommitEditability::Mixed { editable, unpushed } => Ok(CommitEditability::Graph {
            editable: Some(editable),
            not_on_head,
            unpushed_head: Some(unpushed),
            head_fallback: CommitEditBlockReason::OnRemote,
        }),
        other @ (CommitEditability::Loading
        | CommitEditability::Unknown
        | CommitEditability::Graph { .. }) => Ok(other),
    }
}

/// Computes which commits reachable from `HEAD` can be modified locally (not pushed
/// to `@{u}`, `@{push}`, or any `refs/remotes/*`, and with no merge commits in their
/// rebase range). Fails closed (`CommitEditability::Unknown`) on cancellation or git errors.
#[cfg(test)]
pub fn compute_commit_editability(
    repo_root: &Path,
    subdir: Option<&Path>,
    max_commits: usize,
    cancel: &LfsCancelToken,
) -> CommitEditability {
    compute_commit_editability_for_mode(
        repo_root,
        subdir,
        max_commits,
        GitLogMode::Standard,
        cancel,
    )
}

pub fn compute_commit_editability_for_mode(
    repo_root: &Path,
    subdir: Option<&Path>,
    max_commits: usize,
    mode: GitLogMode,
    cancel: &LfsCancelToken,
) -> CommitEditability {
    let result = try_compute_commit_editability(repo_root, subdir, max_commits, mode, cancel);
    if cancel.is_cancelled() {
        return CommitEditability::Unknown;
    }
    result.unwrap_or(CommitEditability::Unknown)
}

pub fn is_unmerged_porcelain_status(status_xy: &str) -> bool {
    matches!(
        status_xy,
        "UU" | "AA" | "DD" | "AU" | "UA" | "DU" | "UD"
    )
}

pub fn is_staged_but_worktree_deleted(status_xy: &str) -> bool {
    matches!(status_xy, "AD" | "MD" | "TD" | "RD" | "CD")
}

fn has_conflicting_untracked_on_disk(repo_root: &Path, item: &DirtyFileItem) -> bool {
    if item.status_xy == "D "
        && std::fs::symlink_metadata(repo_root.join(&item.path)).is_ok()
    {
        return true;
    }
    if item.status_xy.starts_with('R')
        && item
            .orig_path
            .as_ref()
            .is_some_and(|orig| std::fs::symlink_metadata(repo_root.join(orig)).is_ok())
    {
        return true;
    }
    false
}

pub fn is_dirty_item_injectable(repo_root: &Path, item: &DirtyFileItem) -> bool {
    !is_unmerged_porcelain_status(&item.status_xy)
        && !is_staged_but_worktree_deleted(&item.status_xy)
        && !has_conflicting_untracked_on_disk(repo_root, item)
}

fn resolve_git_path(repo_root: &Path, rel: &str) -> Option<PathBuf> {
    let mut cmd = git_command(repo_root);
    cmd.args(["rev-parse", "--git-path", rel]);
    let output = run_cmd_output(&mut cmd, None).ok()??;
    if !output.status.success() {
        return None;
    }
    let raw = strip_trailing_line_endings(&output.stdout);
    if raw.is_empty() {
        return None;
    }
    let path = bytes_to_path_buf(raw);
    Some(if path.is_absolute() {
        path
    } else {
        repo_root.join(path)
    })
}

fn resolve_git_dir(repo_root: &Path, cancel: Option<&LfsCancelToken>) -> Result<PathBuf, String> {
    let mut cmd = git_command(repo_root);
    cmd.args(["rev-parse", "--git-dir"]);
    let Some(output) = run_cmd_output(&mut cmd, cancel)
        .map_err(|err| format!("Failed to inspect repository state: {err}"))?
    else {
        return Err("Cancelled.".into());
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("Failed to inspect repository state: {}", stderr.trim()));
    }
    let raw = strip_trailing_line_endings(&output.stdout);
    if raw.is_empty() {
        return Err("Failed to inspect repository state: empty git directory.".into());
    }
    let path = bytes_to_path_buf(raw);
    let resolved = if path.is_absolute() {
        path
    } else {
        repo_root.join(path)
    };
    if !std::fs::metadata(&resolved).is_ok_and(|meta| meta.is_dir()) {
        return Err(format!(
            "Failed to inspect repository state: git directory '{}' does not exist.",
            resolved.display()
        ));
    }
    Ok(resolved)
}

fn is_rebase_in_progress(repo_root: &Path) -> bool {
    ["rebase-merge", "rebase-apply"]
        .into_iter()
        .any(|name| resolve_git_path(repo_root, name).is_some_and(|p| std::fs::symlink_metadata(p).is_ok()))
}

/// Verifies that no interactive/sequencer operation (`rebase`, `merge`, `cherry-pick`,
/// `revert`, `bisect`) is currently in progress and that the index has no unresolved
/// merge-conflict entries.
#[cfg(test)]
pub fn check_repo_ready_for_rewrite(repo_root: &Path) -> Result<(), String> {
    check_repo_ready_for_rewrite_with_cancel(repo_root, None)
}

fn check_repo_ready_for_rewrite_with_cancel(
    repo_root: &Path,
    cancel: Option<&LfsCancelToken>,
) -> Result<(), String> {
    // Resolve the per-worktree git directory as raw bytes and join each marker directly
    // so paths containing embedded newlines, trailing spaces, or non-UTF-8 bytes stay intact.
    let git_dir = resolve_git_dir(repo_root, cancel)?;
    const MARKERS: &[(&str, &str)] = &[
        ("rebase-merge", "rebase"),
        ("rebase-apply", "rebase"),
        ("MERGE_HEAD", "merge"),
        ("CHERRY_PICK_HEAD", "cherry-pick"),
        ("REVERT_HEAD", "revert"),
        ("BISECT_LOG", "bisect"),
    ];
    for &(marker, op_name) in MARKERS {
        if std::fs::symlink_metadata(git_dir.join(marker)).is_ok() {
            return Err(format!(
                "Cannot rewrite history while a {op_name} is already in progress."
            ));
        }
    }

    let mut unmerged_cmd = git_command(repo_root);
    unmerged_cmd.args(["ls-files", "--unmerged"]);
    let Some(unmerged) = run_cmd_output(&mut unmerged_cmd, cancel)
        .map_err(|err| format!("Failed to inspect index conflict state: {err}"))?
    else {
        return Err("Cancelled.".into());
    };
    if !unmerged.status.success() {
        let stderr = String::from_utf8_lossy(&unmerged.stderr);
        return Err(format!(
            "Failed to inspect index conflict state: {}",
            stderr.trim()
        ));
    }
    if !unmerged.stdout.is_empty() {
        return Err(
            "Cannot rewrite history while the index has unresolved merge conflicts.".into(),
        );
    }
    Ok(())
}

/// Lists uncommitted (staged, unstaged, and untracked) files in `repo_root`,
/// ignoring submodules, for the Inject file picker.
#[cfg(test)]
pub fn list_dirty_files(repo_root: &Path) -> Result<Vec<DirtyFileItem>, String> {
    list_dirty_files_with_cancel(repo_root, None)
}

fn list_dirty_files_with_cancel(
    repo_root: &Path,
    cancel: Option<&LfsCancelToken>,
) -> Result<Vec<DirtyFileItem>, String> {
    let mut cmd = git_command(repo_root);
    cmd.args([
        "status",
        "--porcelain=v1",
        "-z",
        "-uall",
        "--ignore-submodules",
    ]);
    let Some(output) = run_cmd_output(&mut cmd, cancel)
        .map_err(|err| format!("Failed to invoke git status: {err}"))?
    else {
        return Err("Cancelled.".into());
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("git status failed: {}", stderr.trim()));
    }
    Ok(parse_porcelain_dirty_files(&output.stdout))
}

fn parse_porcelain_dirty_files(stdout: &[u8]) -> Vec<DirtyFileItem> {
    let mut items = Vec::new();
    let records: Vec<&[u8]> = stdout.split(|&b| b == 0).collect();
    let mut i = 0;
    while i < records.len() {
        let rec = records[i];
        i += 1;
        if rec.len() < 4 || rec[2] != b' ' {
            continue;
        }
        let x = rec[0] as char;
        let y = rec[1] as char;
        let status_xy = format!("{x}{y}");
        let is_untracked = x == '?' && y == '?';
        let path = bytes_to_path_buf(&rec[3..]);
        let orig_path = if matches!(x, 'R' | 'C') || matches!(y, 'R' | 'C') {
            let orig = records
                .get(i)
                .filter(|r| !r.is_empty())
                .map(|r| bytes_to_path_buf(r));
            if orig.is_some() {
                i += 1;
            }
            orig
        } else {
            None
        };
        items.push(DirtyFileItem {
            status_xy,
            path,
            orig_path,
            is_untracked,
        });
    }
    items
}

const MAX_PREVIEW_BYTES: usize = 256 * 1024;
const PREVIEW_TRUNCATED_SUFFIX: &str = "\x1b[m\n\n... [preview truncated at 256 KiB] ...\n";

fn read_bounded_bytes(reader: impl Read, limit: usize) -> std::io::Result<(Vec<u8>, bool)> {
    let mut buf = Vec::new();
    reader.take((limit + 1) as u64).read_to_end(&mut buf)?;
    let truncated = buf.len() > limit;
    if truncated {
        buf.truncate(limit);
    }
    Ok((buf, truncated))
}

/// Returns the byte length of `bytes` excluding any trailing incomplete ESC or CSI
/// prefix (`ESC`, or `ESC [` followed by ECMA-48 parameter/intermediate bytes
/// `0x20..=0x3f`) so appending a reset/truncation banner keeps escapes well-formed.
fn strip_trailing_incomplete_ansi_len(bytes: &[u8]) -> usize {
    let mut i = bytes.len();
    while i > 0 && (0x20..=0x3f).contains(&bytes[i - 1]) {
        i -= 1;
    }
    if i >= 2 && bytes[i - 2] == 0x1b && bytes[i - 1] == b'[' {
        return i - 2;
    }
    if bytes.last() == Some(&0x1b) {
        return bytes.len() - 1;
    }
    bytes.len()
}

fn format_bounded_preview_bytes(bytes: &[u8], truncated: bool) -> String {
    let slice = if truncated {
        &bytes[..strip_trailing_incomplete_ansi_len(bytes)]
    } else {
        bytes
    };
    let mut text = String::from_utf8_lossy(slice).into_owned();
    if truncated {
        text.push_str(PREVIEW_TRUNCATED_SUFFIX);
    }
    text
}

fn truncate_preview_string(mut text: String, limit: usize) -> String {
    if text.len() <= limit {
        return text;
    }
    let mut end = limit;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let clean_end = strip_trailing_incomplete_ansi_len(&text.as_bytes()[..end]);
    text.truncate(clean_end);
    text.push_str(PREVIEW_TRUNCATED_SUFFIX);
    text
}

fn run_git_command_bounded(
    cmd: &mut std::process::Command,
    limit: usize,
    allow_nonzero: bool,
    cancel: &LfsCancelToken,
) -> Option<String> {
    if cancel.is_cancelled() {
        return None;
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .env("GIT_TERMINAL_PROMPT", "0");
    configure_isolated_process_group(cmd);
    let mut child = cmd.spawn().ok()?;
    if !cancel.register_pid(child.id()) {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    }
    let Some(stdout) = child.stdout.take() else {
        cancel.terminate_and_clear(&mut child);
        return None;
    };
    let (bytes, truncated) = match read_bounded_bytes(stdout, limit) {
        Ok(res) => res,
        Err(_) => {
            cancel.terminate_and_clear(&mut child);
            return None;
        }
    };
    if truncated {
        cancel.terminate_and_clear(&mut child);
        if cancel.is_cancelled() || bytes.is_empty() {
            return None;
        }
        return Some(format_bounded_preview_bytes(&bytes, true));
    }
    let status = wait_registered_child(cancel, &mut child).ok()??;
    if (!allow_nonzero && !status.success()) || bytes.is_empty() {
        return None;
    }
    Some(format_bounded_preview_bytes(&bytes, false))
}

fn run_git_text_bounded(
    repo_root: &Path,
    args: &[&str],
    limit: usize,
    cancel: &LfsCancelToken,
) -> Option<String> {
    let mut cmd = git_command(repo_root);
    cmd.args(args);
    run_git_command_bounded(&mut cmd, limit, false, cancel)
}

#[cfg(test)]
pub fn load_dirty_file_diff_preview(repo_root: &Path, item: &DirtyFileItem) -> String {
    load_dirty_file_diff_preview_cancellable(repo_root, item, &LfsCancelToken::new())
}

fn load_dirty_file_diff_preview_cancellable(
    repo_root: &Path,
    item: &DirtyFileItem,
    cancel: &LfsCancelToken,
) -> String {
    if cancel.is_cancelled() {
        return String::new();
    }
    if item.is_untracked {
        let mut cmd = git_literal_command(repo_root);
        // Prefix with `.` and pass `--` so `-`-prefixed filenames (such as `--output=...`)
        // and a literal `-` filename are treated strictly as paths, not options or stdin.
        cmd.args([
            "diff",
            "--color=always",
            "--no-ext-diff",
            "--no-textconv",
            "--no-index",
            "--",
            "/dev/null",
        ])
        .arg(Path::new(".").join(&item.path));
        // `git diff --no-index` exits 1 when differences exist (normal for untracked files).
        if let Some(text) = run_git_command_bounded(&mut cmd, MAX_PREVIEW_BYTES, true, cancel) {
            return text;
        }
        if cancel.is_cancelled() {
            return String::new();
        }
        return std::fs::File::open(repo_root.join(&item.path))
            .and_then(|file| read_bounded_bytes(file, MAX_PREVIEW_BYTES))
            .map(|(bytes, truncated)| format_bounded_preview_bytes(&bytes, truncated))
            .unwrap_or_else(|_| format!("Untracked file: {}", item.path.display()));
    }
    let mut cmd = git_literal_command(repo_root);
    cmd.args(["diff", "--color=always", "--no-ext-diff", "--no-textconv"]);
    if has_head_commit_with_cancel(repo_root, Some(cancel)) {
        cmd.arg("HEAD");
    }
    cmd.arg("--").arg(&item.path);
    run_git_command_bounded(&mut cmd, MAX_PREVIEW_BYTES, false, cancel)
        .unwrap_or_else(|| format!("No textual diff preview for {}.", item.path.display()))
}

#[derive(Debug)]
pub struct PreparedAmendData {
    pub commit: GitLogCommit,
    pub message: String,
}

/// Validates repository/remote/rebase-range guards and reads the target commit
/// message on a background thread so pressing `Ctrl+M` does not block the UI thread.
pub fn spawn_prepare_amend(
    notifier: crate::RepaintNotifier,
    repo_root: PathBuf,
    commit: GitLogCommit,
) -> GitLogTaskHandle<Result<PreparedAmendData, String>> {
    let (tx, rx) = mpsc::channel();
    let cancel = Arc::new(LfsCancelToken::new());
    let cancel_worker = Arc::clone(&cancel);
    let _ = thread::Builder::new()
        .name("contra-amend-prep".into())
        .spawn(move || {
            if cancel_worker.is_cancelled() {
                return;
            }
            let result = (|| {
                let token = Some(cancel_worker.as_ref());
                check_repo_ready_for_rewrite_with_cancel(&repo_root, token)?;
                if check_commit_on_remote_with_cancel(&repo_root, &commit.full_hash, token)? {
                    return Err(
                        "Cannot amend commit message of commits already on remote.".into(),
                    );
                }
                check_commit_rebase_range_clean_with_cancel(
                    &repo_root,
                    &commit.full_hash,
                    "Cannot amend this commit message because the rebase range contains merge commits.",
                    token,
                )?;
                let message = get_commit_message_with_cancel(&repo_root, &commit.full_hash, token)?;
                Ok(PreparedAmendData { commit, message })
            })();
            if !cancel_worker.is_cancelled() {
                let _ = tx.send(result);
                notifier.request_repaint();
            }
        });
    GitLogTaskHandle { rx, cancel }
}

#[derive(Debug)]
pub struct PreparedInjectData {
    pub commit: GitLogCommit,
    pub files: Vec<DirtyFileItem>,
    pub injectable: Vec<bool>,
}

/// Validates repository/remote guards and enumerates dirty files on a background
/// thread so pressing `Ctrl+I` never blocks the GUI thread on `git status -uall`.
pub fn spawn_prepare_inject(
    notifier: crate::RepaintNotifier,
    repo_root: PathBuf,
    commit: GitLogCommit,
) -> GitLogTaskHandle<Result<PreparedInjectData, String>> {
    let (tx, rx) = mpsc::channel();
    let cancel = Arc::new(LfsCancelToken::new());
    let cancel_worker = Arc::clone(&cancel);
    let worker_notifier = notifier.clone();
    let spawn_res = thread::Builder::new()
        .name("contra-inject-prep".into())
        .spawn(move || {
            let token = Some(cancel_worker.as_ref());
            let result = (|| {
                check_repo_ready_for_rewrite_with_cancel(&repo_root, token)?;
                if check_commit_on_remote_with_cancel(&repo_root, &commit.full_hash, token)? {
                    return Err("Cannot inject into commits already on remote.".into());
                }
                check_commit_rebase_range_clean_with_cancel(
                    &repo_root,
                    &commit.full_hash,
                    "Cannot inject into this commit because the rebase range contains merge commits.",
                    token,
                )?;
                let files = list_dirty_files_with_cancel(&repo_root, token)?;
                if files.is_empty() {
                    return Err("Inject is only available when the worktree is dirty.".into());
                }
                let injectable = files
                    .iter()
                    .map(|item| is_dirty_item_injectable(&repo_root, item))
                    .collect();
                Ok(PreparedInjectData {
                    commit,
                    files,
                    injectable,
                })
            })();
            if !cancel_worker.is_cancelled() {
                let _ = tx.send(result);
                worker_notifier.request_repaint();
            }
        });
    if spawn_res.is_err() {
        notifier.request_repaint();
    }
    GitLogTaskHandle { rx, cancel }
}

pub fn spawn_dirty_file_preview(
    notifier: crate::RepaintNotifier,
    generation: u64,
    repo_root: PathBuf,
    item: DirtyFileItem,
) -> GitLogTaskHandle<GitLogPreviewResult> {
    let (tx, rx) = mpsc::channel();
    let cancel = Arc::new(LfsCancelToken::new());
    let cancel_worker = Arc::clone(&cancel);
    let tx_err = tx.clone();
    let notifier_err = notifier.clone();
    if let Err(err) = thread::Builder::new()
        .name("contra-dirty-preview".into())
        .spawn(move || {
            if cancel_worker.is_cancelled() {
                return;
            }
            let text = load_dirty_file_diff_preview_cancellable(&repo_root, &item, &cancel_worker);
            if !cancel_worker.is_cancelled() {
                let _ = tx.send(GitLogPreviewResult { generation, text });
                notifier.request_repaint();
            }
        })
    {
        let _ = tx_err.send(GitLogPreviewResult {
            generation,
            text: format!("Failed to spawn diff preview thread: {err}"),
        });
        notifier_err.request_repaint();
    }
    GitLogTaskHandle { rx, cancel }
}

fn get_commit_message_with_cancel(
    repo_root: &Path,
    commit_hash: &str,
    cancel: Option<&LfsCancelToken>,
) -> Result<String, String> {
    let mut cmd = git_command(repo_root);
    cmd.args([
        "log",
        "-1",
        "--no-show-signature",
        "--format=%B",
        commit_hash,
        "--",
    ]);
    let Some(output) = run_cmd_output(&mut cmd, cancel)
        .map_err(|err| format!("Failed to read commit message: {err}"))?
    else {
        return Err("Cancelled.".into());
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("Failed to read commit message: {}", stderr.trim()));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Strips `#` comment lines and surrounding blank lines (matching Git's default
/// commit message cleanup).
pub fn strip_commit_message_comments(raw: &str) -> String {
    let kept: Vec<&str> = raw
        .lines()
        .filter(|line| !line.starts_with('#'))
        .collect();
    let start = kept.iter().position(|l| !l.trim().is_empty());
    let Some(start) = start else {
        return String::new();
    };
    let end = kept
        .iter()
        .rposition(|l| !l.trim().is_empty())
        .unwrap_or(start);
    let mut out = kept[start..=end].join("\n");
    out.push('\n');
    out
}

/// Returns `true` when any merge commit exists in the history rewritten by
/// rebasing from `target_hash` (`<target_hash>^..HEAD`, or `HEAD` for a root
/// commit), including when `target_hash` itself is a merge commit.
fn has_merges_in_rebase_range(
    repo_root: &Path,
    target_hash: &str,
    has_parent: bool,
    cancel: Option<&LfsCancelToken>,
) -> Result<bool, String> {
    let range = if has_parent {
        format!("{target_hash}^..HEAD")
    } else {
        "HEAD".to_owned()
    };
    let mut cmd = git_command(repo_root);
    cmd.args(["rev-list", "--merges", "--max-count=1", &range]);
    let Some(output) = run_cmd_output(&mut cmd, cancel)
        .map_err(|err| format!("Failed to check for merge commits: {err}"))?
    else {
        return Err("Cancelled.".into());
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "Failed to check for merge commits: {}",
            stderr.trim()
        ));
    }
    Ok(!String::from_utf8_lossy(&output.stdout).trim().is_empty())
}

/// Non-interactive `GIT_EDITOR` command so automated git operations fail fast
/// instead of launching a user's interactive editor headless and hanging.
const NON_INTERACTIVE_GIT_EDITOR: &str = "sh -c 'exit 1' --";

/// Sequence editor for Inject: moves only `$CONTRA_FIXUP_COMMIT` immediately
/// after `$CONTRA_FIXUP_TARGET` as `fixup`, leaving any other `fixup!`/`squash!`
/// commits in the range untouched.
const INJECT_SEQUENCE_EDITOR: &str = "sh -c '
tmp=\"$1.tmp\"
fixup_rest=\"\"
while IFS= read -r line || [ -n \"$line\" ]; do
  case \"$line\" in
    pick\\ *)
      rest=\"${line#pick }\"
      sha=\"${rest%% *}\"
      if [ -n \"$sha\" ]; then
        case \"$CONTRA_FIXUP_COMMIT\" in
          \"$sha\"*) fixup_rest=\"$rest\" ;;
        esac
      fi
      ;;
  esac
done < \"$1\"
if [ -z \"$fixup_rest\" ]; then
  printf \"contra: fixup commit not found in rebase todo\\n\" >&2
  exit 1
fi
found_target=0
while IFS= read -r line || [ -n \"$line\" ]; do
  case \"$line\" in
    pick\\ *)
      rest=\"${line#pick }\"
      sha=\"${rest%% *}\"
      if [ -n \"$sha\" ]; then
        case \"$CONTRA_FIXUP_COMMIT\" in
          \"$sha\"*) continue ;;
        esac
        case \"$CONTRA_FIXUP_TARGET\" in
          \"$sha\"*)
            printf \"%s\\n\" \"$line\"
            printf \"fixup %s\\n\" \"$fixup_rest\"
            found_target=1
            continue
            ;;
        esac
      fi
      ;;
  esac
  printf \"%s\\n\" \"$line\"
done < \"$1\" > \"$tmp\"
if [ \"$found_target\" -ne 1 ]; then
  rm -f \"$tmp\"
  printf \"contra: target commit not found in rebase todo\\n\" >&2
  exit 1
fi
mv \"$tmp\" \"$1\"
' --";

/// Sequence editor for Amend: changes only `$CONTRA_REWORD_TARGET`'s `pick`
/// line to `reword` and fails if the target commit is not present.
const AMEND_SEQUENCE_EDITOR: &str = "sh -c '
tmp=\"$1.tmp\"
found_target=0
while IFS= read -r line || [ -n \"$line\" ]; do
  case \"$line\" in
    pick\\ *)
      rest=\"${line#pick }\"
      sha=\"${rest%% *}\"
      if [ -n \"$sha\" ]; then
        case \"$CONTRA_REWORD_TARGET\" in
          \"$sha\"*)
            printf \"reword %s\\n\" \"$rest\"
            found_target=1
            ;;
          *) printf \"%s\\n\" \"$line\" ;;
        esac
      else
        printf \"%s\\n\" \"$line\"
      fi
      ;;
    *) printf \"%s\\n\" \"$line\" ;;
  esac
done < \"$1\" > \"$tmp\"
if [ \"$found_target\" -ne 1 ]; then
  rm -f \"$tmp\"
  printf \"contra: target commit not found in rebase todo\\n\" >&2
  exit 1
fi
mv \"$tmp\" \"$1\"
' --";

/// Splits selected dirty items into paths needing `git add` (unstaged or
/// untracked worktree changes only, excluding rename/copy origins) and the full
/// pathspec list needed by `git commit --fixup -- <paths>`.
fn collect_inject_paths<'a>(items: &'a [DirtyFileItem]) -> (Vec<&'a Path>, Vec<&'a Path>) {
    let mut add_paths: Vec<&'a Path> = Vec::with_capacity(items.len());
    let mut add_seen: HashSet<&'a Path> = HashSet::with_capacity(items.len());
    let mut commit_paths: Vec<&'a Path> = Vec::with_capacity(items.len());
    let mut commit_seen: HashSet<&'a Path> = HashSet::with_capacity(items.len());

    for item in items {
        let path = item.path.as_path();
        if commit_seen.insert(path) {
            commit_paths.push(path);
        }
        // Only staged renames (`R`) need the old path in `git commit -- <paths>`
        // so the deletion of the source path is committed; staged copies (`C`)
        // leave the original path intact and must not commit unrelated edits to it.
        if item.status_xy.starts_with('R') {
            if let Some(orig) = &item.orig_path {
                let orig_path = orig.as_path();
                if commit_seen.insert(orig_path) {
                    commit_paths.push(orig_path);
                }
            }
        }
        // Only paths with worktree changes (porcelain column Y != ' ') or
        // untracked files need `git add`. Staged deletions (`D `) and rename
        // origins (`orig_path`) do not exist in the worktree or index and
        // would cause `git add` to fail with a pathspec error.
        let worktree_status = item.status_xy.as_bytes().get(1).copied().unwrap_or(b' ');
        if (item.is_untracked || worktree_status != b' ') && add_seen.insert(path) {
            add_paths.push(path);
        }
    }

    (add_paths, commit_paths)
}

/// Returns `true` when a line emitted by a git subprocess indicates a warning
/// or recoverable conflict (such as an autostash conflict) that should remain
/// visible even if git exits with status 0.
fn line_indicates_git_warning(line: &str) -> bool {
    let trimmed = line.trim_start();
    let lower = trimmed.to_ascii_lowercase();
    lower.starts_with("warning:")
        || lower.starts_with("error:")
        || trimmed.starts_with("CONFLICT (")
        || trimmed.starts_with("CONFLICT:")
        || lower.contains("applying autostash resulted in conflicts")
        || lower.contains("applying autostash failed")
        || lower.contains("your changes are safe in the stash")
}

/// Serializes streamed command output, tracks whether a trailing newline is
/// needed before emitting synthetic headers or status lines, and records
/// whether subprocess output contained any warning/conflict diagnostics.
struct MutationLogSink<'a> {
    needs_newline: Mutex<bool>,
    has_warnings: AtomicBool,
    emit: &'a (dyn Fn(String) + Sync),
}

impl<'a> MutationLogSink<'a> {
    fn new(emit: &'a (dyn Fn(String) + Sync)) -> Self {
        Self {
            needs_newline: Mutex::new(false),
            has_warnings: AtomicBool::new(false),
            emit,
        }
    }

    fn has_warnings(&self) -> bool {
        self.has_warnings.load(Ordering::Relaxed)
    }

    fn record_warning_if_line_start(&self, text: &str, at_line_start: bool) {
        if at_line_start && line_indicates_git_warning(text) {
            self.has_warnings.store(true, Ordering::Relaxed);
        }
    }

    fn emit_raw(&self, text: String) {
        if text.is_empty() {
            return;
        }
        let mut needs_nl = self.needs_newline.lock().unwrap_or_else(|e| e.into_inner());
        *needs_nl = !text.ends_with('\n');
        drop(needs_nl);
        (self.emit)(text);
    }

    #[cfg(test)]
    fn emit_subprocess_chunk(&self, text: String, at_line_start: bool) {
        if text.is_empty() {
            return;
        }
        self.record_warning_if_line_start(&text, at_line_start);
        self.emit_raw(text);
    }

    fn emit_line(&self, line: &str) {
        let mut needs_nl = self.needs_newline.lock().unwrap_or_else(|e| e.into_inner());
        let formatted = if *needs_nl {
            format!("\n{line}\n")
        } else {
            format!("{line}\n")
        };
        *needs_nl = false;
        drop(needs_nl);
        (self.emit)(formatted);
    }
}

fn shell_quote_for_log(arg: &str) -> String {
    const NEEDS_QUOTE: &[char] = &[
        ' ', '\t', '\n', '\r', '\'', '"', '\\', '$', '`', '*', '?', '[', ']', '(', ')', ';', '&',
        '|', '<', '>', '#', '!',
    ];
    if !arg.is_empty() && !arg.contains(NEEDS_QUOTE) {
        return arg.to_owned();
    }
    let escaped = arg.replace('\'', "'\\''");
    format!("'{escaped}'")
}

fn format_git_command_for_log(cmd: &Command) -> String {
    let args: Vec<String> = cmd
        .get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    // Skip the internal leading `-C <repo_root>` added by `git_command`.
    let display_args = if args.len() >= 2 && args[0] == "-C" {
        &args[2..]
    } else {
        &args[..]
    };
    let mut out = String::from("$ git");
    for arg in display_args {
        out.push(' ');
        out.push_str(&shell_quote_for_log(arg));
    }
    out
}

const MAX_STREAM_CHUNK_BYTES: usize = 8 * 1024;

/// Decodes the valid UTF-8 prefix of `buf` (replacing invalid sequences with
/// U+FFFD), retaining any incomplete trailing multi-byte sequence in `buf`
/// until `eof` so multi-byte characters split across pipe reads stay intact.
fn decode_utf8_prefix_lossy(buf: &mut Vec<u8>, eof: bool) -> String {
    let mut out = String::new();
    while !buf.is_empty() {
        match std::str::from_utf8(buf) {
            Ok(valid) => {
                out.push_str(valid);
                buf.clear();
                break;
            }
            Err(err) => {
                let valid_up_to = err.valid_up_to();
                if valid_up_to > 0 {
                    // Safety: `from_utf8` verified `buf[..valid_up_to]` is valid UTF-8.
                    out.push_str(std::str::from_utf8(&buf[..valid_up_to]).unwrap());
                }
                match err.error_len() {
                    Some(bad_len) => {
                        out.push('\u{FFFD}');
                        buf.drain(..valid_up_to + bad_len);
                    }
                    None => {
                        if eof {
                            out.push('\u{FFFD}');
                            buf.clear();
                        } else if valid_up_to > 0 {
                            buf.drain(..valid_up_to);
                        }
                        break;
                    }
                }
            }
        }
    }
    out
}

/// Streams a subprocess pipe into `on_chunk` in bounded chunks, splitting on both
/// `\n` and `\r` (collapsing `\r\n` across buffer boundaries) so live progress
/// updates appear immediately without unbounded line buffering.
#[cfg(test)]
fn stream_pipe_lines<R: Read>(reader: R, mut on_chunk: impl FnMut(String, bool)) {
    stream_pipe_lines_until(reader, |text, at_line_start| {
        on_chunk(text, at_line_start);
        true
    });
}

fn stream_pipe_lines_until<R: Read>(reader: R, mut on_chunk: impl FnMut(String, bool) -> bool) {
    let mut buf_reader = BufReader::new(reader);
    let mut raw = Vec::new();
    let mut pending_cr = false;
    let mut at_line_start = true;

    loop {
        let avail = match buf_reader.fill_buf() {
            Ok(&[]) => break,
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        if pending_cr {
            pending_cr = false;
            if avail[0] == b'\n' {
                buf_reader.consume(1);
                continue;
            }
        }

        let max_take = MAX_STREAM_CHUNK_BYTES.saturating_sub(raw.len()).max(1);
        let window = &avail[..avail.len().min(max_take)];
        if let Some(pos) = window.iter().position(|&b| b == b'\n' || b == b'\r') {
            raw.extend_from_slice(&window[..pos]);
            raw.push(b'\n');
            let consumed = if window[pos] == b'\r' {
                if pos + 1 < avail.len() && avail[pos + 1] == b'\n' {
                    pos + 2
                } else {
                    pending_cr = true;
                    pos + 1
                }
            } else {
                pos + 1
            };
            buf_reader.consume(consumed);
            let text = decode_utf8_prefix_lossy(&mut raw, false);
            if !on_chunk(text, at_line_start) {
                return;
            }
            at_line_start = true;
        } else {
            raw.extend_from_slice(window);
            let consumed = window.len();
            buf_reader.consume(consumed);
            if raw.len() >= MAX_STREAM_CHUNK_BYTES {
                let text = decode_utf8_prefix_lossy(&mut raw, false);
                if !on_chunk(text, at_line_start) {
                    return;
                }
                at_line_start = false;
            }
        }
    }

    if !raw.is_empty() {
        let text = decode_utf8_prefix_lossy(&mut raw, true);
        let _ = on_chunk(text, at_line_start);
    }
}

fn format_exit_status(status: ExitStatus) -> String {
    match status.code() {
        Some(code) => format!("exit code {code}"),
        None => "terminated by signal".into(),
    }
}

const PIPE_EVENT_CHANNEL_CAP: usize = 1024;
const MUTATION_COALESCE_BYTES: usize = 16 * 1024;
const POST_EXIT_PIPE_DRAIN_WAIT: Duration = Duration::from_millis(250);
const MUTATION_COALESCE_INTERVAL: Duration = Duration::from_millis(16);

enum StreamingCommandError {
    Cancelled,
    Failed(String),
}

enum PipeEvent {
    Chunk { text: String, at_line_start: bool },
    Eof,
}

struct StopOnDrop(Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// Coalesces bursts of streamed subprocess output lines into bounded chunks while
/// still flushing promptly on leading edges, size limits, and idle intervals so
/// noisy hooks do not flood the UI channel or lose line-start warning detection.
struct SubprocessChunkBatcher<'a, 'b> {
    sink: &'a MutationLogSink<'b>,
    buf: String,
    last_flush: Option<Instant>,
}

impl<'a, 'b> SubprocessChunkBatcher<'a, 'b> {
    fn new(sink: &'a MutationLogSink<'b>) -> Self {
        Self {
            sink,
            buf: String::new(),
            last_flush: None,
        }
    }

    fn push(&mut self, text: String, at_line_start: bool) {
        if text.is_empty() {
            return;
        }
        self.sink.record_warning_if_line_start(&text, at_line_start);
        self.buf.push_str(&text);
        if self.buf.len() >= MUTATION_COALESCE_BYTES
            || self
                .last_flush
                .is_none_or(|t| t.elapsed() >= MUTATION_COALESCE_INTERVAL)
        {
            self.flush();
        }
    }

    fn flush(&mut self) {
        if self.buf.is_empty() {
            return;
        }
        let chunk = std::mem::take(&mut self.buf);
        self.sink.emit_raw(chunk);
        self.last_flush = Some(Instant::now());
    }
}

impl Drop for SubprocessChunkBatcher<'_, '_> {
    fn drop(&mut self) {
        self.flush();
    }
}

#[allow(clippy::too_many_arguments)]
fn finish_cancelled_streaming_command(
    cancel: &LfsCancelToken,
    child: &mut std::process::Child,
    grace: Duration,
    label: &str,
    pipe_rx: &mpsc::Receiver<PipeEvent>,
    open_pipes: &mut usize,
    batcher: &mut SubprocessChunkBatcher<'_, '_>,
    stop_readers: &AtomicBool,
    sink: &MutationLogSink<'_>,
) -> Result<(), StreamingCommandError> {
    // Drain bounded pipe events during the grace wait (capped per tick so a noisy
    // child cannot delay the grace deadline) so an exit-0 race does not block in
    // `write()` before exiting and still scans trailing output for warnings.
    let status = cancel.terminate_gracefully_and_clear_with_tick(child, grace, || {
        for _ in 0..PIPE_EVENT_CHANNEL_CAP {
            match pipe_rx.try_recv() {
                Ok(PipeEvent::Chunk {
                    text,
                    at_line_start,
                }) => batcher.push(text, at_line_start),
                Ok(PipeEvent::Eof) => *open_pipes = open_pipes.saturating_sub(1),
                Err(_) => break,
            }
        }
    });
    if status.is_some_and(|s| s.success()) {
        drain_post_exit_pipes(pipe_rx, open_pipes, batcher, None);
        batcher.flush();
        sink.emit_line(&format!(
            "[{label} already completed before cancellation took effect]"
        ));
        return Ok(());
    }
    stop_readers.store(true, Ordering::Release);
    batcher.flush();
    sink.emit_line(&format!("[{label} cancelled]"));
    Err(StreamingCommandError::Cancelled)
}

fn send_pipe_event(
    tx: &mpsc::SyncSender<PipeEvent>,
    mut event: PipeEvent,
    stop: &AtomicBool,
) -> bool {
    loop {
        match tx.try_send(event) {
            Ok(()) => return true,
            Err(mpsc::TrySendError::Full(returned)) => {
                if stop.load(Ordering::Acquire) {
                    return false;
                }
                event = returned;
                thread::sleep(Duration::from_millis(5));
            }
            Err(mpsc::TrySendError::Disconnected(_)) => return false,
        }
    }
}

fn spawn_pipe_reader<R: Read + Send + 'static>(
    name: &str,
    pipe: R,
    tx: mpsc::SyncSender<PipeEvent>,
    stop: Arc<AtomicBool>,
) -> bool {
    thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            stream_pipe_lines_until(pipe, |text, at_line_start| {
                send_pipe_event(
                    &tx,
                    PipeEvent::Chunk {
                        text,
                        at_line_start,
                    },
                    &stop,
                )
            });
            let _ = send_pipe_event(&tx, PipeEvent::Eof, &stop);
        })
        .is_ok()
}

/// Runs a git command with non-interactive stdio in an isolated process group,
/// streaming combined stdout and stderr into `sink` concurrently with child
/// wait and cancellation checks so orphaned pipe holders cannot block exit or
/// cancellation.
fn run_streaming_git_command(
    cmd: &mut Command,
    label: &str,
    sink: &MutationLogSink<'_>,
    cancel: &LfsCancelToken,
) -> Result<(), StreamingCommandError> {
    const MAX_PIPE_EVENTS_PER_TICK: usize = 64;

    if cancel.is_cancelled() {
        sink.emit_line(&format!("[Cancelled before running {label}]"));
        return Err(StreamingCommandError::Cancelled);
    }

    sink.emit_line(&format_git_command_for_log(cmd));
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("GIT_TERMINAL_PROMPT", "0");
    configure_isolated_process_group(cmd);

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) => {
            let msg = format!("Failed to run {label}: {err}");
            sink.emit_line(&msg);
            return Err(StreamingCommandError::Failed(msg));
        }
    };

    const MUTATION_CANCEL_GRACE: Duration = Duration::from_millis(400);

    // Spawn pipe readers before checking registration so a process finishing
    // during graceful teardown cannot block on a full pipe and its trailing
    // diagnostics remain available for warning detection if it exits 0.
    let (pipe_tx, pipe_rx) = mpsc::sync_channel(PIPE_EVENT_CHANNEL_CAP);
    let stop_readers = Arc::new(AtomicBool::new(false));
    let _stop_guard = StopOnDrop(Arc::clone(&stop_readers));
    let mut open_pipes = 0usize;
    if let Some(out_pipe) = child.stdout.take() {
        if spawn_pipe_reader(
            "contra-git-stdout",
            out_pipe,
            pipe_tx.clone(),
            Arc::clone(&stop_readers),
        ) {
            open_pipes += 1;
        }
    }
    if let Some(err_pipe) = child.stderr.take() {
        if spawn_pipe_reader(
            "contra-git-stderr",
            err_pipe,
            pipe_tx.clone(),
            Arc::clone(&stop_readers),
        ) {
            open_pipes += 1;
        }
    }
    drop(pipe_tx);

    let mut batcher = SubprocessChunkBatcher::new(sink);

    if !cancel.register_pid_graceful(child.id()) {
        return finish_cancelled_streaming_command(
            cancel,
            &mut child,
            MUTATION_CANCEL_GRACE,
            label,
            &pipe_rx,
            &mut open_pipes,
            &mut batcher,
            &stop_readers,
            sink,
        );
    }

    let mut poll_ms = 5u64;
    let status = loop {
        // Bound each non-blocking drain burst so continuous output cannot starve
        // cancellation checks or child exit polling.
        for _ in 0..MAX_PIPE_EVENTS_PER_TICK {
            match pipe_rx.try_recv() {
                Ok(PipeEvent::Chunk {
                    text,
                    at_line_start,
                }) => batcher.push(text, at_line_start),
                Ok(PipeEvent::Eof) => open_pipes = open_pipes.saturating_sub(1),
                Err(_) => break,
            }
        }
        if cancel.is_cancelled() {
            return finish_cancelled_streaming_command(
                cancel,
                &mut child,
                MUTATION_CANCEL_GRACE,
                label,
                &pipe_rx,
                &mut open_pipes,
                &mut batcher,
                &stop_readers,
                sink,
            );
        }
        match cancel.try_wait_and_clear(&mut child) {
            Ok(Some(status)) => break status,
            Ok(None) => match pipe_rx.recv_timeout(Duration::from_millis(poll_ms)) {
                Ok(PipeEvent::Chunk {
                    text,
                    at_line_start,
                }) => batcher.push(text, at_line_start),
                Ok(PipeEvent::Eof) => open_pipes = open_pipes.saturating_sub(1),
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    batcher.flush();
                    poll_ms = 25;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    batcher.flush();
                    open_pipes = 0;
                    thread::sleep(Duration::from_millis(poll_ms));
                    poll_ms = 25;
                }
            },
            Err(err) => {
                stop_readers.store(true, Ordering::Release);
                let _ = cancel.terminate_gracefully_and_clear(&mut child, MUTATION_CANCEL_GRACE);
                batcher.flush();
                let msg = format!("Failed to wait for {label}: {err}");
                sink.emit_line(&msg);
                return Err(StreamingCommandError::Failed(msg));
            }
        }
    };

    // When `status.success()` is true, always drain trailing buffered output (even
    // if cancellation raced after exit) so warnings such as autostash conflicts are
    // scanned before reporting success.
    drain_post_exit_pipes(
        &pipe_rx,
        &mut open_pipes,
        &mut batcher,
        (!status.success()).then_some(cancel),
    );
    batcher.flush();

    // Honor an exit-0 child status even if cancellation raced with completion or
    // post-exit pipe draining so callers do not roll back a finished operation.
    if status.success() {
        if cancel.is_cancelled() {
            sink.emit_line(&format!(
                "[{label} already completed before cancellation took effect]"
            ));
        }
        return Ok(());
    }

    if cancel.is_cancelled() {
        sink.emit_line(&format!("[{label} cancelled]"));
        return Err(StreamingCommandError::Cancelled);
    }

    let status_desc = format_exit_status(status);
    sink.emit_line(&format!("[{label} failed ({status_desc})]"));
    Err(StreamingCommandError::Failed(format!(
        "{label} failed ({status_desc})."
    )))
}

fn drain_post_exit_pipes(
    pipe_rx: &Receiver<PipeEvent>,
    open_pipes: &mut usize,
    batcher: &mut SubprocessChunkBatcher<'_, '_>,
    abort_on_cancel: Option<&LfsCancelToken>,
) {
    const MAX_POST_EXIT_DRAIN_BYTES: usize = 8 * 1024 * 1024;
    let mut idle_wait = Duration::ZERO;
    let mut drained_bytes = 0usize;
    while *open_pipes > 0
        && drained_bytes < MAX_POST_EXIT_DRAIN_BYTES
        && abort_on_cancel.is_none_or(|c| !c.is_cancelled())
    {
        let Some(remaining) = POST_EXIT_PIPE_DRAIN_WAIT.checked_sub(idle_wait) else {
            break;
        };
        let wait_start = Instant::now();
        let recv = pipe_rx.recv_timeout(remaining);
        idle_wait = idle_wait.saturating_add(wait_start.elapsed());
        match recv {
            Ok(PipeEvent::Chunk {
                text,
                at_line_start,
            }) => {
                drained_bytes = drained_bytes.saturating_add(text.len());
                batcher.push(text, at_line_start);
            }
            Ok(PipeEvent::Eof) => *open_pipes = open_pipes.saturating_sub(1),
            Err(mpsc::RecvTimeoutError::Timeout | mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
}

#[cfg(test)]
fn collect_mutation_result(
    work: impl FnOnce(&(dyn Fn(String) + Sync), &LfsCancelToken) -> GitLogMutationOutcome,
) -> Result<String, String> {
    let log = Mutex::new(String::new());
    let cancel = LfsCancelToken::new();
    match work(
        &|chunk| {
            log.lock().unwrap_or_else(|e| e.into_inner()).push_str(&chunk);
        },
        &cancel,
    ) {
        GitLogMutationOutcome::Succeeded { summary, .. } => Ok(summary),
        GitLogMutationOutcome::Cancelled(err) | GitLogMutationOutcome::Failed(err) => {
            let captured = log.into_inner().unwrap_or_else(|e| e.into_inner());
            let trimmed = captured.trim();
            if trimmed.is_empty() || trimmed == err.trim() {
                Err(err)
            } else {
                Err(format!("{err}\n{trimmed}"))
            }
        }
    }
}

struct MutationWorkerGuard {
    state: Arc<Mutex<MutationChannelState>>,
    notifier: crate::RepaintNotifier,
}

impl Drop for MutationWorkerGuard {
    fn drop(&mut self) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .finished = true;
        self.notifier.request_repaint();
    }
}

fn spawn_mutation<F>(notifier: crate::RepaintNotifier, work: F) -> GitLogMutationHandle
where
    F: FnOnce(&(dyn Fn(String) + Sync), &LfsCancelToken) -> GitLogMutationOutcome + Send + 'static,
{
    let state = Arc::new(Mutex::new(MutationChannelState::default()));
    let cancel = Arc::new(LfsCancelToken::new());
    let repaint_pending = Arc::new(AtomicBool::new(false));
    let state_worker = Arc::clone(&state);
    let cancel_worker = Arc::clone(&cancel);
    let repaint_worker = Arc::clone(&repaint_pending);
    let worker_notifier = notifier.clone();
    let _ = thread::Builder::new()
        .name("contra-git-mut".into())
        .spawn(move || {
            let _finish_guard = MutationWorkerGuard {
                state: Arc::clone(&state_worker),
                notifier: worker_notifier.clone(),
            };
            let out_state = Arc::clone(&state_worker);
            let out_notifier = worker_notifier.clone();
            let outcome = work(
                &move |chunk| {
                    out_state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push_chunk(chunk);
                    if !repaint_worker.swap(true, Ordering::SeqCst) {
                        out_notifier.request_repaint();
                    }
                },
                &cancel_worker,
            );
            let mut guard = state_worker.lock().unwrap_or_else(|e| e.into_inner());
            guard.outcome = Some(outcome);
            guard.finished = true;
            drop(guard);
            worker_notifier.request_repaint();
        })
        .map_err(|err| {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            guard.outcome = Some(GitLogMutationOutcome::Failed(format!(
                "Failed to start git worker thread: {err}"
            )));
            guard.finished = true;
            drop(guard);
            notifier.request_repaint();
        });
    GitLogMutationHandle {
        state,
        #[cfg(test)]
        test_rx: None,
        cancel,
        repaint_pending,
    }
}

/// Byte-level snapshot of `.git/index` taken before mutating staging commands so
/// failed/cancelled `git add`/`git commit` steps or aborted pre-flight rebases can
/// restore the user's original staged state atomically via `<index>.lock`.
struct IndexSnapshot {
    index_path: PathBuf,
    bytes: Option<Vec<u8>>,
    permissions: Option<std::fs::Permissions>,
}

impl IndexSnapshot {
    fn capture(repo_root: &Path) -> Option<Self> {
        let index_path = resolve_git_path(repo_root, "index")?;
        let permissions = std::fs::metadata(&index_path).ok().map(|m| m.permissions());
        let bytes = match std::fs::read(&index_path) {
            Ok(data) => Some(data),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(_) => return None,
        };
        Some(Self {
            index_path,
            bytes,
            permissions,
        })
    }

    fn restore(&self) -> bool {
        let mut lock_os = self.index_path.as_os_str().to_os_string();
        lock_os.push(".lock");
        let lock_path = PathBuf::from(lock_os);

        // Participate directly in Git's atomic `<index>.lock` protocol (`O_CREAT | O_EXCL`)
        // so concurrent Git processes cannot race with the index restoration.
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        let Ok(mut lock_file) = opts.open(&lock_path) else {
            return false;
        };

        match &self.bytes {
            Some(data) => {
                if let Some(perms) = &self.permissions {
                    let _ = lock_file.set_permissions(perms.clone());
                }
                let wrote_ok = lock_file.write_all(data).is_ok() && lock_file.flush().is_ok();
                drop(lock_file);
                if wrote_ok && std::fs::rename(&lock_path, &self.index_path).is_ok() {
                    return true;
                }
                let _ = std::fs::remove_file(&lock_path);
                false
            }
            None => {
                drop(lock_file);
                let _ = std::fs::remove_file(&self.index_path);
                let _ = std::fs::remove_file(&lock_path);
                true
            }
        }
    }
}

fn has_no_unmerged_entries(repo_root: &Path, cancel: Option<&LfsCancelToken>) -> bool {
    let mut cmd = git_command(repo_root);
    cmd.args(["ls-files", "--unmerged"]);
    run_cmd_output(&mut cmd, cancel)
        .ok()
        .flatten()
        .is_some_and(|o| o.status.success() && o.stdout.is_empty())
}

/// Captures any staged index diff (`HEAD` vs `.git/index`) as a normalized binary
/// patch immune to user `diff.noprefix`, `diff.renames`, and `textconv` settings so
/// staged changes unrelated to `git rebase --autostash` can be re-staged afterward.
/// Returns `Err(())` when cancelled so callers abort instead of skipping restoration.
fn capture_staged_patch(
    repo_root: &Path,
    cancel: Option<&LfsCancelToken>,
) -> Result<Option<Vec<u8>>, ()> {
    let mut cmd = git_command(repo_root);
    cmd.args([
        "diff",
        "--cached",
        "--binary",
        "--full-index",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        "--src-prefix=a/",
        "--dst-prefix=b/",
        "--no-renames",
        "--ignore-submodules",
    ]);
    let Some(output) = run_cmd_output(&mut cmd, cancel).ok().flatten() else {
        return if cancel.is_some_and(LfsCancelToken::is_cancelled) {
            Err(())
        } else {
            Ok(None)
        };
    };
    if output.status.success() && !output.stdout.is_empty() {
        Ok(Some(output.stdout))
    } else {
        Ok(None)
    }
}

fn restore_staged_patch(repo_root: &Path, patch: &[u8], sink: &MutationLogSink<'_>) {
    let Ok(patch_path) = create_private_temp_bytes("contra-staged-restore", patch) else {
        sink.emit_line(
            "warning: could not allocate temp file to re-stage unselected staged changes.",
        );
        sink.has_warnings.store(true, Ordering::Relaxed);
        return;
    };
    let mut apply_cmd = git_command(repo_root);
    apply_cmd
        .args(["apply", "--cached", "--whitespace=nowarn", "--"])
        .arg(&patch_path);
    let status = run_cmd_status(&mut apply_cmd, None);
    let _ = std::fs::remove_file(&patch_path);
    if !status.ok().flatten().is_some_and(|s| s.success()) {
        sink.emit_line(
            "warning: unselected staged changes remain in the working tree because automatic re-staging conflicted.",
        );
        sink.has_warnings.store(true, Ordering::Relaxed);
    }
}

const MAX_INLINE_ARGV_PATHS: usize = 200;
const MAX_INLINE_ARGV_BYTES: usize = 16 * 1024;

fn paths_exceed_inline_argv(paths: &[&Path]) -> bool {
    if paths.len() > MAX_INLINE_ARGV_PATHS {
        return true;
    }
    let total_bytes: usize = paths.iter().map(|p| p.as_os_str().len() + 1).sum();
    total_bytes > MAX_INLINE_ARGV_BYTES
}

fn write_nul_pathspec_file(prefix: &str, paths: &[&Path]) -> Result<PathBuf, String> {
    let mut buf = Vec::new();
    for path in paths {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            buf.extend_from_slice(path.as_os_str().as_bytes());
        }
        #[cfg(not(unix))]
        {
            buf.extend_from_slice(path.to_string_lossy().as_bytes());
        }
        buf.push(0);
    }
    create_private_temp_bytes(prefix, &buf)
}

fn append_paths_or_pathspec_file(
    cmd: &mut Command,
    prefix: &str,
    paths: &[&Path],
) -> Result<Option<PathBuf>, String> {
    if paths_exceed_inline_argv(paths) {
        let spec_file = write_nul_pathspec_file(prefix, paths)?;
        let mut flag = OsString::from("--pathspec-from-file=");
        flag.push(spec_file.as_os_str());
        cmd.arg(flag).arg("--pathspec-file-nul");
        Ok(Some(spec_file))
    } else {
        cmd.arg("--").args(paths);
        Ok(None)
    }
}

fn validate_inject_items(repo_root: &Path, items: &[DirtyFileItem]) -> Result<(), String> {
    for item in items {
        if is_unmerged_porcelain_status(&item.status_xy) {
            return Err(format!(
                "Cannot inject '{}' because it has unresolved merge conflicts.",
                item.path.display()
            ));
        }
        if is_staged_but_worktree_deleted(&item.status_xy) {
            return Err(format!(
                "Cannot inject '{}' (status {}): file is staged in the index but deleted in the working tree. Restore or unstage it first.",
                item.path.display(),
                item.status_xy
            ));
        }
        if has_conflicting_untracked_on_disk(repo_root, item) {
            return Err(format!(
                "Cannot inject staged deletion/rename of '{}' (status {}) while an untracked file exists at the removed path on disk.",
                item.path.display(),
                item.status_xy
            ));
        }
    }
    Ok(())
}

struct InjectTargetPlan {
    head_hash: String,
    is_head: bool,
    has_parent: bool,
}

fn check_commit_rewrite_position(
    repo_root: &Path,
    target_hash: &str,
    merge_err_msg: &str,
    cancel: Option<&LfsCancelToken>,
) -> Result<InjectTargetPlan, String> {
    let head_hash = resolve_head_hash(repo_root, cancel)
        .ok_or_else(|| "Failed to resolve HEAD.".to_owned())?;
    let is_head = head_hash == target_hash;
    let has_parent = if is_head {
        false
    } else {
        if !is_ancestor_checked(repo_root, target_hash, "HEAD", cancel)? {
            return Err(
                "Target commit is no longer an ancestor of HEAD. Refresh the Git log and try again."
                    .into(),
            );
        }
        let hp = commit_has_parent(repo_root, target_hash, cancel)?;
        if has_merges_in_rebase_range(repo_root, target_hash, hp, cancel)? {
            return Err(merge_err_msg.to_owned());
        }
        hp
    };
    Ok(InjectTargetPlan {
        head_hash,
        is_head,
        has_parent,
    })
}

/// Verifies that `target_hash` is `HEAD` or an ancestor of `HEAD` with no merge commits
/// in its rebase range (`target^..HEAD`, or `HEAD` for a root commit).
fn check_commit_rebase_range_clean_with_cancel(
    repo_root: &Path,
    target_hash: &str,
    merge_err_msg: &str,
    cancel: Option<&LfsCancelToken>,
) -> Result<(), String> {
    check_commit_rewrite_position(repo_root, target_hash, merge_err_msg, cancel).map(|_| ())
}

fn restore_index_snapshot(index_snapshot: Option<&IndexSnapshot>) -> (bool, &'static str) {
    match index_snapshot.map(IndexSnapshot::restore) {
        Some(true) => (true, "restored previous staged index."),
        Some(false) => (
            false,
            "warning: could not restore previous staged index (check for a stale .git/index.lock).",
        ),
        None => (
            false,
            "warning: previous staged index snapshot was unavailable (check 'git status' and any stale .git/index.lock).",
        ),
    }
}

/// Restores `index_snapshot` after a failed or cancelled commit step only when
/// `HEAD` still equals `expected_head`; restoring the pre-commit index onto a
/// newly created commit would stage the inverse diff.
fn describe_post_commit_cleanup(
    repo_root: &Path,
    expected_head: &str,
    index_snapshot: Option<&IndexSnapshot>,
) -> String {
    match resolve_head_hash(repo_root, None) {
        Some(cur) if !expected_head.is_empty() && cur == expected_head => {
            restore_index_snapshot(index_snapshot).1.to_owned()
        }
        Some(cur) => {
            let exp_short = &expected_head[..expected_head.len().min(7)];
            let cur_short = &cur[..cur.len().min(7)];
            format!(
                "HEAD already moved from {exp_short} to {cur_short}, so the index was left untouched to avoid staging an inverse diff. Run 'git status' or 'git reset --soft {expected_head}' if needed."
            )
        }
        None => "could not verify HEAD, so the staged index was left untouched. Check 'git status' and any stale .git/index.lock.".to_owned(),
    }
}

enum FixupRollback {
    NotPerformed,
    RolledBack {
        index_restored: bool,
        note: &'static str,
    },
}

/// Returns `Some(Ok(refname))` when `HEAD` is symbolic (e.g. `refs/heads/main`),
/// `Some(Err(()))` when `HEAD` is detached, or `None` on cancellation/error.
fn resolve_head_ref_state(
    repo_root: &Path,
    cancel: Option<&LfsCancelToken>,
) -> Option<Result<Vec<u8>, ()>> {
    let mut cmd = git_command(repo_root);
    cmd.args(["symbolic-ref", "-q", "HEAD"]);
    let output = run_cmd_output(&mut cmd, cancel).ok()??;
    if output.status.success() {
        let trimmed = output.stdout.strip_suffix(b"\n").unwrap_or(&output.stdout);
        let trimmed = trimmed.strip_suffix(b"\r").unwrap_or(trimmed);
        Some(Ok(trimmed.to_vec()))
    } else if output.status.code() == Some(1) {
        Some(Err(()))
    } else {
        None
    }
}

/// Verifies that `HEAD` (`cur_head`) is the temporary single-parent `fixup! `
/// commit directly atop `expected_parent` before rolling it back with `--soft`.
fn is_expected_fixup_commit(repo_root: &Path, cur_head: &str, expected_parent: &str) -> bool {
    let mut cmd = git_command(repo_root);
    cmd.args(["log", "-1", "--format=%H%x00%P%x00%s", "HEAD", "--"]);
    let Ok(Some(output)) = run_cmd_output(&mut cmd, None) else {
        return false;
    };
    if !output.status.success() {
        return false;
    }
    let mut parts = output.stdout.splitn(3, |&b| b == 0);
    let (Some(hash), Some(parents), Some(subject)) = (parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    hash == cur_head.as_bytes()
        && parents == expected_parent.as_bytes()
        && subject.starts_with(b"fixup! ")
}

fn cancelled_fixup_outcome(rollback: FixupRollback, fallback_msg: &str) -> GitLogMutationOutcome {
    match rollback {
        FixupRollback::RolledBack {
            index_restored: true,
            ..
        } => GitLogMutationOutcome::Cancelled(
            "Inject cancelled; rolled back temporary fixup commit.".into(),
        ),
        FixupRollback::RolledBack {
            index_restored: false,
            note,
        } => GitLogMutationOutcome::Cancelled(format!(
            "Inject cancelled; rolled back temporary fixup commit; {note}"
        )),
        FixupRollback::NotPerformed => GitLogMutationOutcome::Cancelled(fallback_msg.into()),
    }
}

fn preflight_inject_target(
    repo_root: &Path,
    target_hash: &str,
    items: &[DirtyFileItem],
    cancel: Option<&LfsCancelToken>,
) -> Result<InjectTargetPlan, String> {
    if items.is_empty() {
        return Err("Select at least one file to inject.".into());
    }
    check_repo_ready_for_rewrite_with_cancel(repo_root, cancel)?;
    validate_inject_items(repo_root, items)?;
    if check_commit_on_remote_with_cancel(repo_root, target_hash, cancel)? {
        return Err("Cannot inject into commits already on remote.".into());
    }
    check_commit_rewrite_position(
        repo_root,
        target_hash,
        "Cannot inject into this commit because the rebase range contains merge commits.",
        cancel,
    )
}

/// Amends `HEAD` (verified to equal `head_hash` by `preflight_inject_target`)
/// with `commit_paths`.
fn inject_into_head_via_amend(
    repo_root: &Path,
    head_hash: &str,
    item_count: usize,
    commit_paths: &[&Path],
    index_snapshot: Option<&IndexSnapshot>,
    sink: &MutationLogSink<'_>,
    cancel: &LfsCancelToken,
) -> GitLogMutationOutcome {
    let mut amend_cmd = git_literal_command(repo_root);
    amend_cmd.args(["commit", "--amend", "--no-edit"]);
    let spec_file =
        match append_paths_or_pathspec_file(&mut amend_cmd, "contra-inject-commit", commit_paths) {
            Ok(file) => file,
            Err(err) => {
                let (_, note) = restore_index_snapshot(index_snapshot);
                let msg = format!("{err}; {note}");
                sink.emit_line(&msg);
                return GitLogMutationOutcome::Failed(msg);
            }
        };
    amend_cmd.env("GIT_EDITOR", NON_INTERACTIVE_GIT_EDITOR);
    let amend_res = run_streaming_git_command(&mut amend_cmd, "git commit --amend", sink, cancel);
    if let Some(f) = spec_file {
        let _ = std::fs::remove_file(f);
    }
    match amend_res {
        Ok(()) => {
            let short = &head_hash[..head_hash.len().min(7)];
            GitLogMutationOutcome::Succeeded {
                summary: format!("Injected {item_count} file(s) into {short}."),
                has_warnings: sink.has_warnings(),
            }
        }
        Err(StreamingCommandError::Cancelled) => {
            let note = describe_post_commit_cleanup(repo_root, head_hash, index_snapshot);
            sink.emit_line(&format!("[{note}]"));
            GitLogMutationOutcome::Cancelled(format!(
                "Inject cancelled during git commit --amend; {note}"
            ))
        }
        Err(StreamingCommandError::Failed(err)) => {
            let note = describe_post_commit_cleanup(repo_root, head_hash, index_snapshot);
            sink.emit_line(&format!("[{note}]"));
            GitLogMutationOutcome::Failed(format!("{err} ({note})"))
        }
    }
}

/// Fixes up `target_hash` with the selected dirty files (using direct `git commit --amend --no-edit`
/// when `target_hash` is `HEAD`, or `git commit --fixup` + `git rebase -i --no-autosquash --autostash`
/// for earlier commits while preserving `.git/index` across failures and `--autostash`).
#[cfg(test)]
pub fn inject_files_into_commit(
    repo_root: &Path,
    target_hash: &str,
    items: &[DirtyFileItem],
) -> Result<String, String> {
    collect_mutation_result(|emit, cancel| {
        inject_files_into_commit_streaming(repo_root, target_hash, items, emit, cancel)
    })
}

pub fn inject_files_into_commit_streaming(
    repo_root: &Path,
    target_hash: &str,
    items: &[DirtyFileItem],
    on_output: &(dyn Fn(String) + Sync),
    cancel: &LfsCancelToken,
) -> GitLogMutationOutcome {
    let sink = MutationLogSink::new(on_output);
    let plan = match preflight_inject_target(repo_root, target_hash, items, Some(cancel)) {
        Ok(plan) => plan,
        Err(err) if cancel.is_cancelled() => {
            sink.emit_line(&err);
            return GitLogMutationOutcome::Cancelled("Inject cancelled.".into());
        }
        Err(err) => {
            sink.emit_line(&err);
            return GitLogMutationOutcome::Failed(err);
        }
    };

    let index_snapshot = IndexSnapshot::capture(repo_root);
    let (add_paths, commit_paths) = collect_inject_paths(items);

    if !add_paths.is_empty() {
        let mut add_cmd = git_literal_command(repo_root);
        add_cmd.arg("add");
        let spec_file =
            match append_paths_or_pathspec_file(&mut add_cmd, "contra-inject-add", &add_paths) {
                Ok(file) => file,
                Err(err) => {
                    sink.emit_line(&err);
                    return GitLogMutationOutcome::Failed(err);
                }
            };
        let add_res = run_streaming_git_command(&mut add_cmd, "git add", &sink, cancel);
        if let Some(f) = spec_file {
            let _ = std::fs::remove_file(f);
        }
        match add_res {
            Ok(()) => {}
            Err(StreamingCommandError::Cancelled) => {
                let (_, note) = restore_index_snapshot(index_snapshot.as_ref());
                return GitLogMutationOutcome::Cancelled(format!(
                    "Inject cancelled before creating commit; {note}"
                ));
            }
            Err(StreamingCommandError::Failed(err)) => {
                let (_, note) = restore_index_snapshot(index_snapshot.as_ref());
                return GitLogMutationOutcome::Failed(format!("{err} ({note})"));
            }
        }
    }

    if plan.is_head {
        return inject_into_head_via_amend(
            repo_root,
            &plan.head_hash,
            items.len(),
            &commit_paths,
            index_snapshot.as_ref(),
            &sink,
            cancel,
        );
    }

    let initial_head_ref = resolve_head_ref_state(repo_root, Some(cancel));
    if cancel.is_cancelled() {
        let (_, note) = restore_index_snapshot(index_snapshot.as_ref());
        return GitLogMutationOutcome::Cancelled(format!(
            "Inject cancelled before creating commit; {note}"
        ));
    }

    let mut commit_cmd = git_literal_command(repo_root);
    commit_cmd
        .arg("commit")
        .arg(format!("--fixup={target_hash}"));
    let spec_file = match append_paths_or_pathspec_file(
        &mut commit_cmd,
        "contra-inject-commit",
        &commit_paths,
    ) {
        Ok(file) => file,
        Err(err) => {
            let (_, note) = restore_index_snapshot(index_snapshot.as_ref());
            let msg = format!("{err}; {note}");
            sink.emit_line(&msg);
            return GitLogMutationOutcome::Failed(msg);
        }
    };
    commit_cmd.env("GIT_EDITOR", NON_INTERACTIVE_GIT_EDITOR);
    let commit_res =
        run_streaming_git_command(&mut commit_cmd, "git commit --fixup", &sink, cancel);
    if let Some(f) = spec_file {
        let _ = std::fs::remove_file(f);
    }
    match commit_res {
        Ok(()) => {}
        Err(StreamingCommandError::Cancelled) => {
            let note =
                describe_post_commit_cleanup(repo_root, &plan.head_hash, index_snapshot.as_ref());
            sink.emit_line(&format!("[{note}]"));
            return GitLogMutationOutcome::Cancelled(format!(
                "Inject cancelled during git commit --fixup; {note}"
            ));
        }
        Err(StreamingCommandError::Failed(err)) => {
            let note =
                describe_post_commit_cleanup(repo_root, &plan.head_hash, index_snapshot.as_ref());
            sink.emit_line(&format!("[{note}]"));
            return GitLogMutationOutcome::Failed(format!("{err} ({note})"));
        }
    }

    let rollback_unstarted_fixup =
        |sink: &MutationLogSink<'_>, expected_fixup: Option<&str>| -> FixupRollback {
            if is_rebase_in_progress(repo_root) || plan.head_hash.is_empty() {
                return FixupRollback::NotPerformed;
            }
            let Some(initial_ref) = initial_head_ref.as_ref() else {
                return FixupRollback::NotPerformed;
            };
            if resolve_head_ref_state(repo_root, None).as_ref() != Some(initial_ref) {
                return FixupRollback::NotPerformed;
            }
            let cur_head = resolve_head_hash(repo_root, None).unwrap_or_default();
            if cur_head.is_empty() || cur_head == plan.head_hash {
                return FixupRollback::NotPerformed;
            }
            if expected_fixup.is_some_and(|expected| cur_head != expected) {
                return FixupRollback::NotPerformed;
            }
            if !is_expected_fixup_commit(repo_root, &cur_head, &plan.head_hash) {
                return FixupRollback::NotPerformed;
            }
            let mut reset_cmd = git_command(repo_root);
            reset_cmd.args(["reset", "--soft", &plan.head_hash]);
            let reset_ok = run_cmd_status(&mut reset_cmd, None)
                .ok()
                .flatten()
                .is_some_and(|s| s.success());
            if reset_ok {
                let (index_restored, note) = restore_index_snapshot(index_snapshot.as_ref());
                sink.emit_line(&format!("[Rolled back temporary fixup commit; {note}]"));
                FixupRollback::RolledBack {
                    index_restored,
                    note,
                }
            } else {
                FixupRollback::NotPerformed
            }
        };

    let fixup_hash = resolve_head_hash(repo_root, Some(cancel)).unwrap_or_default();
    if cancel.is_cancelled() {
        let expected = (!fixup_hash.is_empty()).then_some(fixup_hash.as_str());
        return cancelled_fixup_outcome(
            rollback_unstarted_fixup(&sink, expected),
            "Inject cancelled after creating fixup commit. Check 'git status' and 'git log'.",
        );
    }
    if fixup_hash.is_empty() || fixup_hash == target_hash {
        let msg = "Failed to determine newly created fixup commit hash.";
        sink.emit_line(msg);
        return GitLogMutationOutcome::Failed(msg.into());
    }

    let Ok(unselected_staged_patch) = capture_staged_patch(repo_root, Some(cancel)) else {
        return cancelled_fixup_outcome(
            rollback_unstarted_fixup(&sink, Some(&fixup_hash)),
            "Inject cancelled after creating fixup commit. Check 'git status' and 'git log'.",
        );
    };

    let mut rebase_cmd = git_command(repo_root);
    rebase_cmd.args([
        "-c",
        "rebase.abbreviateCommands=false",
        "rebase",
        "-i",
        "--no-autosquash",
        "--autostash",
        "--no-rebase-merges",
    ]);
    if plan.has_parent {
        rebase_cmd.arg(format!("{target_hash}^"));
    } else {
        rebase_cmd.arg("--root");
    }
    rebase_cmd
        .env("CONTRA_FIXUP_TARGET", target_hash)
        .env("CONTRA_FIXUP_COMMIT", &fixup_hash)
        .env("GIT_SEQUENCE_EDITOR", INJECT_SEQUENCE_EDITOR)
        .env("GIT_EDITOR", NON_INTERACTIVE_GIT_EDITOR);

    match run_streaming_git_command(&mut rebase_cmd, "git rebase", &sink, cancel) {
        Ok(()) => {
            if let Some(patch) = &unselected_staged_patch {
                // Pass `None` because the rebase already completed cleanly and
                // restoring unrelated staged changes must not be skipped on a
                // late cancel race.
                if has_no_unmerged_entries(repo_root, None) {
                    restore_staged_patch(repo_root, patch, &sink);
                }
            }
            let short = &target_hash[..target_hash.len().min(7)];
            GitLogMutationOutcome::Succeeded {
                summary: format!("Injected {} file(s) into {short}.", items.len()),
                has_warnings: sink.has_warnings(),
            }
        }
        Err(StreamingCommandError::Cancelled) => cancelled_fixup_outcome(
            rollback_unstarted_fixup(&sink, Some(&fixup_hash)),
            "Inject cancelled during git rebase. Run 'git rebase --abort' if a rebase is in progress, and 'git reset HEAD~1' to undo the fixup commit if needed.",
        ),
        Err(StreamingCommandError::Failed(err)) => {
            match rollback_unstarted_fixup(&sink, Some(&fixup_hash)) {
            FixupRollback::RolledBack {
                index_restored: true,
                ..
            } => GitLogMutationOutcome::Failed(format!(
                "{err} Rolled back temporary fixup commit."
            )),
            FixupRollback::RolledBack {
                index_restored: false,
                note,
            } => GitLogMutationOutcome::Failed(format!(
                "{err} Rolled back temporary fixup commit; {note}"
            )),
            FixupRollback::NotPerformed => GitLogMutationOutcome::Failed(format!(
                "{err} Resolve conflicts (or run 'git rebase --skip' if a commit became empty) and run 'git rebase --continue', or abort with 'git rebase --abort' and undo the fixup commit with 'git reset HEAD~1'."
            )),
            }
        }
    }
}

pub fn spawn_inject_files(
    notifier: crate::RepaintNotifier,
    repo_root: PathBuf,
    target_hash: String,
    items: Vec<DirtyFileItem>,
) -> GitLogMutationHandle {
    spawn_mutation(notifier, move |emit, cancel| {
        inject_files_into_commit_streaming(&repo_root, &target_hash, &items, emit, cancel)
    })
}

/// Creates a unique, owner-only temporary file in the OS temp directory using
/// `create_new(true)` so it cannot follow pre-existing symlinks or collide across tabs.
pub fn create_private_temp_file(prefix: &str, content: &str) -> Result<PathBuf, String> {
    create_private_temp_bytes(prefix, content.as_bytes())
}

fn create_private_temp_bytes(prefix: &str, content: &[u8]) -> Result<PathBuf, String> {
    use std::collections::hash_map::RandomState;
    use std::hash::BuildHasher as _;
    use std::time::SystemTime;

    static NEXT_NONCE: AtomicU64 = AtomicU64::new(1);
    let pid = std::process::id();
    let temp_dir = std::env::temp_dir();
    for _ in 0..64 {
        let nonce = NEXT_NONCE.fetch_add(1, Ordering::Relaxed);
        let rand = RandomState::new().hash_one((pid, nonce, SystemTime::now()));
        let path = temp_dir.join(format!("{prefix}-{pid}-{nonce}-{rand:016x}.txt"));
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&path) {
            Ok(mut file) => {
                if let Err(err) = file.write_all(content) {
                    let _ = std::fs::remove_file(&path);
                    return Err(format!("Failed to write temp file: {err}"));
                }
                return Ok(path);
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(format!("Failed to create temp file: {err}")),
        }
    }
    Err("Failed to allocate a unique temporary file.".into())
}

/// Amends/rewords the commit message of `target_hash` (using `git commit --amend --only`
/// when `target_hash` is `HEAD`, or `git rebase -i --autostash` for earlier commits).
#[cfg(test)]
pub fn amend_commit_message(
    repo_root: &Path,
    target_hash: &str,
    raw_message: &str,
) -> Result<String, String> {
    collect_mutation_result(|emit, cancel| {
        amend_commit_message_streaming(repo_root, target_hash, raw_message, emit, cancel)
    })
}

pub fn amend_commit_message_streaming(
    repo_root: &Path,
    target_hash: &str,
    raw_message: &str,
    on_output: &(dyn Fn(String) + Sync),
    cancel: &LfsCancelToken,
) -> GitLogMutationOutcome {
    let sink = MutationLogSink::new(on_output);
    if let Err(err) = check_repo_ready_for_rewrite_with_cancel(repo_root, Some(cancel)) {
        sink.emit_line(&err);
        return if cancel.is_cancelled() {
            GitLogMutationOutcome::Cancelled("Amend cancelled.".into())
        } else {
            GitLogMutationOutcome::Failed(err)
        };
    }
    match check_commit_on_remote_with_cancel(repo_root, target_hash, Some(cancel)) {
        Ok(true) => {
            let msg = "Cannot amend commit message of commits already on remote.";
            sink.emit_line(msg);
            return GitLogMutationOutcome::Failed(msg.into());
        }
        Ok(false) => {}
        Err(err) => {
            sink.emit_line(&err);
            return if cancel.is_cancelled() {
                GitLogMutationOutcome::Cancelled("Amend cancelled.".into())
            } else {
                GitLogMutationOutcome::Failed(err)
            };
        }
    }
    let cleaned = strip_commit_message_comments(raw_message);
    if cleaned.trim().is_empty() {
        let msg = "Aborting amend: commit message is empty.";
        sink.emit_line(msg);
        return GitLogMutationOutcome::Failed(msg.into());
    }

    let InjectTargetPlan {
        is_head,
        has_parent,
        ..
    } = match check_commit_rewrite_position(
        repo_root,
        target_hash,
        "Cannot amend this commit message because the rebase range contains merge commits.",
        Some(cancel),
    ) {
        Ok(plan) => plan,
        Err(err) => {
            sink.emit_line(&err);
            return if cancel.is_cancelled() {
                GitLogMutationOutcome::Cancelled("Amend cancelled.".into())
            } else {
                GitLogMutationOutcome::Failed(err)
            };
        }
    };

    let msg_path = match create_private_temp_file(
        &format!("contra-amend-apply-{}", &target_hash[..target_hash.len().min(12)]),
        &cleaned,
    ) {
        Ok(path) => path,
        Err(err) => {
            sink.emit_line(&err);
            return GitLogMutationOutcome::Failed(err);
        }
    };

    let result = if is_head {
        // Use `--cleanup=whitespace` because `#` comments were already stripped by
        // `strip_commit_message_comments`, preventing a custom `core.commentChar`
        // from deleting non-`#` lines unexpectedly.
        let mut cmd = git_command(repo_root);
        cmd.args(["commit", "--amend", "--only", "--cleanup=whitespace", "-F"])
            .arg(&msg_path)
            .env("GIT_EDITOR", NON_INTERACTIVE_GIT_EDITOR);
        match run_streaming_git_command(&mut cmd, "git commit --amend", &sink, cancel) {
            Ok(()) => {
                let short = &target_hash[..target_hash.len().min(7)];
                GitLogMutationOutcome::Succeeded {
                    summary: format!("Amended commit message for {short}."),
                    has_warnings: sink.has_warnings(),
                }
            }
            Err(StreamingCommandError::Cancelled) => GitLogMutationOutcome::Cancelled(
                "Amend cancelled. Check 'git status' to verify repository state.".into(),
            ),
            Err(StreamingCommandError::Failed(err)) => GitLogMutationOutcome::Failed(err),
        }
    } else {
        let msg_editor = "sh -c 'cp -- \"$CONTRA_COMMIT_MSG_FILE\" \"$1\"' --";
        match capture_staged_patch(repo_root, Some(cancel)) {
            Err(()) => GitLogMutationOutcome::Cancelled("Amend cancelled.".into()),
            Ok(staged_patch) => {
                let mut rebase_cmd = git_command(repo_root);
                rebase_cmd.args([
                    "-c",
                    "rebase.abbreviateCommands=false",
                    "-c",
                    "commit.cleanup=whitespace",
                    "rebase",
                    "-i",
                    "--no-autosquash",
                    "--autostash",
                    "--no-rebase-merges",
                ]);
                if has_parent {
                    rebase_cmd.arg(format!("{target_hash}^"));
                } else {
                    rebase_cmd.arg("--root");
                }
                rebase_cmd
                    .env("CONTRA_REWORD_TARGET", target_hash)
                    .env("CONTRA_COMMIT_MSG_FILE", &msg_path)
                    .env("GIT_SEQUENCE_EDITOR", AMEND_SEQUENCE_EDITOR)
                    .env("GIT_EDITOR", msg_editor);

                match run_streaming_git_command(&mut rebase_cmd, "git rebase", &sink, cancel) {
                    Ok(()) => {
                        if let Some(patch) = &staged_patch {
                            // Pass `None` because the rebase already completed cleanly
                            // and staged-change restoration is post-commit cleanup.
                            if has_no_unmerged_entries(repo_root, None) {
                                restore_staged_patch(repo_root, patch, &sink);
                            }
                        }
                        let short = &target_hash[..target_hash.len().min(7)];
                        GitLogMutationOutcome::Succeeded {
                            summary: format!("Amended commit message for {short}."),
                            has_warnings: sink.has_warnings(),
                        }
                    }
                    Err(StreamingCommandError::Cancelled) => GitLogMutationOutcome::Cancelled(
                        "Amend cancelled during git rebase. Run 'git rebase --abort' if a rebase is in progress."
                            .into(),
                    ),
                    Err(StreamingCommandError::Failed(err)) => GitLogMutationOutcome::Failed(
                        format!(
                            "{err} Resolve in your terminal with 'git rebase --continue' or 'git rebase --abort'."
                        ),
                    ),
                }
            }
        }
    };

    let _ = std::fs::remove_file(&msg_path);
    result
}

pub fn spawn_amend_commit_message(
    notifier: crate::RepaintNotifier,
    repo_root: PathBuf,
    target_hash: String,
    raw_message: String,
) -> GitLogMutationHandle {
    spawn_mutation(notifier, move |emit, cancel| {
        amend_commit_message_streaming(&repo_root, &target_hash, &raw_message, emit, cancel)
    })
}

fn format_repo_summary_preview(header: &str, dir: &Path, cancel: &LfsCancelToken) -> String {
    let mut out = format!("\x1b[36m{header}\x1b[m\n");
    if out.len() < MAX_PREVIEW_BYTES && !cancel.is_cancelled() {
        let remaining = MAX_PREVIEW_BYTES - out.len();
        if let Some(status) = run_git_text_bounded(
            dir,
            &["-c", "color.status=always", "status", "--short"],
            remaining,
            cancel,
        ) {
            if !status.trim().is_empty() {
                out.push('\n');
                out.push_str(&status);
            }
        }
    }
    if out.len() < MAX_PREVIEW_BYTES && !cancel.is_cancelled() {
        let remaining = MAX_PREVIEW_BYTES - out.len();
        if let Some(log) = run_git_text_bounded(
            dir,
            &["log", "-n", "5", "--oneline", SHORT_HASH_ABBREV_ARG, "--color=always"],
            remaining,
            cancel,
        ) {
            if !log.trim().is_empty() {
                out.push_str("\n\x1b[36mRecent commits:\x1b[m\n");
                out.push_str(&log);
            }
        }
    }
    out
}

fn load_row_preview(
    repo_root: &Path,
    row: &GitLogRow,
    submodules: &[SubmoduleInfo],
    cancel: &LfsCancelToken,
) -> String {
    if cancel.is_cancelled() {
        return String::new();
    }
    match row {
        GitLogRow::Commit(commit) => run_git_text_bounded(
            repo_root,
            &[
                "show",
                "--stat",
                "--color=always",
                "--format=fuller",
                &commit.full_hash,
            ],
            MAX_PREVIEW_BYTES,
            cancel,
        )
        .unwrap_or_else(|| format!("Failed to load details for commit {}.", commit.short_hash)),
        GitLogRow::LocalChanges => {
            let mut out = String::new();
            if let Some(status) = run_git_text_bounded(
                repo_root,
                &[
                    "-c",
                    "color.status=always",
                    "status",
                    "--short",
                    "--ignore-submodules",
                ],
                MAX_PREVIEW_BYTES,
                cancel,
            ) {
                if !status.trim().is_empty() {
                    out.push_str(&status);
                }
            }
            if !cancel.is_cancelled()
                && has_head_commit_with_cancel(repo_root, Some(cancel))
                && out.len() < MAX_PREVIEW_BYTES
            {
                let remaining = MAX_PREVIEW_BYTES - out.len();
                if let Some(stat) = run_git_text_bounded(
                    repo_root,
                    &[
                        "diff",
                        "--stat",
                        "--color=always",
                        "--ignore-submodules",
                        "HEAD",
                    ],
                    remaining,
                    cancel,
                ) {
                    if !stat.trim().is_empty() {
                        if !out.is_empty() {
                            out.push('\n');
                        }
                        out.push_str(&stat);
                    }
                }
            }
            if out.trim().is_empty() {
                "No local changes.".into()
            } else {
                truncate_preview_string(out, MAX_PREVIEW_BYTES)
            }
        }
        GitLogRow::AllSubmodules => {
            let mut out = String::new();
            if let Some(main_status) = run_git_text_bounded(
                repo_root,
                &[
                    "-c",
                    "color.status=always",
                    "status",
                    "--short",
                    "--ignore-submodules",
                ],
                MAX_PREVIEW_BYTES,
                cancel,
            ) {
                if !main_status.trim().is_empty() {
                    out.push_str("\x1b[36m=== (Main Repository) ===\x1b[m\n");
                    out.push_str(&main_status);
                    out.push('\n');
                }
            }
            for sub in submodules.iter().filter(|s| s.dirty) {
                if cancel.is_cancelled() || out.len() >= MAX_PREVIEW_BYTES {
                    break;
                }
                let remaining = MAX_PREVIEW_BYTES - out.len();
                if let Some(sub_status) = run_git_text_bounded(
                    &sub.abs_path,
                    &["-c", "color.status=always", "status", "--short"],
                    remaining,
                    cancel,
                ) {
                    if !sub_status.trim().is_empty() {
                        out.push_str(&format!("\x1b[36m=== {} ===\x1b[m\n", sub.rel_path.display()));
                        out.push_str(&sub_status);
                        out.push('\n');
                    }
                }
            }
            if out.trim().is_empty() {
                "No dirty changes across repository or submodules.".into()
            } else {
                truncate_preview_string(out, MAX_PREVIEW_BYTES)
            }
        }
        GitLogRow::AndroidRepo(repo_top) => format!(
            "\x1b[36mAndroid Repo Workspace: {}\x1b[m\n\nPress Enter or double-click to open the repo workspace in this tab.",
            repo_top.display()
        ),
        GitLogRow::ParentRepo(parent_dir) => truncate_preview_string(
            format_repo_summary_preview(
                &format!("Parent Repository: {}", parent_dir.display()),
                parent_dir,
                cancel,
            ),
            MAX_PREVIEW_BYTES,
        ),
        GitLogRow::DirtySubmodule(sub) => truncate_preview_string(
            format_repo_summary_preview(
                &format!("Submodule: {}", sub.rel_path.display()),
                &sub.abs_path,
                cancel,
            ),
            MAX_PREVIEW_BYTES,
        ),
        GitLogRow::SubmodulesMenu => {
            if submodules.is_empty() {
                return "No initialized submodules.".into();
            }
            let mut out = String::from("\x1b[36mSubmodules:\x1b[m\n\n");
            for sub in submodules {
                if sub.dirty {
                    out.push_str(&format!(
                        "  {}  \x1b[31m(dirty)\x1b[m\n",
                        sub.rel_path.display()
                    ));
                } else {
                    out.push_str(&format!("  {}\n", sub.rel_path.display()));
                }
            }
            truncate_preview_string(out, MAX_PREVIEW_BYTES)
        }
        GitLogRow::GraphConnector { .. } | GitLogRow::Separator { .. } => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::process::Command;

    #[test]
    fn find_submodule_by_initial_matches_first_entry_case_insensitively() {
        let sub = |p: &str| SubmoduleInfo {
            rel_path: PathBuf::from(p),
            abs_path: PathBuf::from("/repo").join(p),
            dirty: false,
        };
        let subs = vec![sub("Alpha"), sub("beta"), sub("bravo"), sub("ext/charlie")];
        assert_eq!(find_submodule_by_initial(&subs, 'a'), Some(0));
        assert_eq!(find_submodule_by_initial(&subs, 'B'), Some(1));
        assert_eq!(find_submodule_by_initial(&subs, 'e'), Some(3));
        assert_eq!(find_submodule_by_initial(&subs, 'c'), None);
        assert_eq!(find_submodule_by_initial(&[], 'a'), None);
    }

    fn run_git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .env("LC_ALL", "C")
            .env("GIT_AUTHOR_NAME", "Test User")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test User")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("git command should run");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    #[test]
    fn parse_decorations_skips_tags_splits_head_and_classifies_remote_refs() {
        let local = |name: &str| GitLogBranch {
            name: name.to_owned(),
            kind: GitLogBranchKind::Local,
        };
        let remote = |name: &str| GitLogBranch {
            name: name.to_owned(),
            kind: GitLogBranchKind::Remote,
        };
        let other = |name: &str| GitLogBranch {
            name: name.to_owned(),
            kind: GitLogBranchKind::Other,
        };
        assert_eq!(
            parse_decorations(
                "HEAD -> refs/heads/feature/sub, refs/remotes/origin/main, tag: refs/tags/v1.0, refs/heads/main"
            ),
            vec![
                local("feature/sub"),
                remote("origin/main"),
                local("main"),
            ]
        );
        assert_eq!(
            parse_decorations("HEAD -> refs/heads/main, refs/heads/main, tag: refs/tags/v2.0"),
            vec![local("main")]
        );
        assert_eq!(
            parse_decorations("refs/remotes/origin/HEAD -> refs/remotes/origin/main"),
            vec![remote("origin/HEAD"), remote("origin/main")]
        );
        // Valid ref names containing `,` or `->` must not be split apart.
        assert_eq!(
            parse_decorations(
                "tag: refs/tags/v1,2, refs/remotes/origin/a,b, refs/heads/fix->perf, refs/stash"
            ),
            vec![
                remote("origin/a,b"),
                local("fix->perf"),
                other("refs/stash"),
            ]
        );
        assert_eq!(parse_decorations("HEAD"), vec![other("HEAD")]);
        assert_eq!(parse_decorations("grafted"), vec![other("grafted")]);
        assert_eq!(parse_decorations(""), Vec::<GitLogBranch>::new());
    }

    #[test]
    fn parse_git_log_output_marks_upstream_base() {
        let raw = b"aaaa1111\x1faaaa111\x1f2026-12-18 10:00:00\x1fdev@example.com\x1fHEAD -> refs/heads/main\x1fSecond commit\0\
bbbb2222\x1fbbbb222\x1f2026-12-17 09:00:00\x1fdev@example.com\x1frefs/remotes/origin/main\x1fFirst commit\0";
        let mut bases = HashSet::new();
        bases.insert("bbbb2222".to_owned());
        let commits = parse_git_log_output(raw, &bases);
        assert_eq!(commits.len(), 2);
        assert_eq!(commits[0].short_hash, "aaaa111");
        assert_eq!(
            commits[0].branches,
            vec![GitLogBranch {
                name: "main".into(),
                kind: GitLogBranchKind::Local,
            }]
        );
        assert!(!commits[0].is_upstream_base);
        assert_eq!(commits[0].subject, "Second commit");
        assert!(commits[1].is_upstream_base);
        assert_eq!(
            commits[1].branches,
            vec![GitLogBranch {
                name: "origin/main".into(),
                kind: GitLogBranchKind::Remote,
            }]
        );
    }

    #[test]
    fn load_git_log_and_build_diff_requests_work_on_real_repo() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        run_git(root, &["init", "-q"]);
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join("a.txt"), "one\n").unwrap();
        run_git(root, &["add", "a.txt"]);
        run_git(root, &["commit", "-q", "-m", "initial commit"]);
        let c1 = run_git(root, &["rev-parse", "HEAD"]);

        fs::write(root.join("sub/b.txt"), "two\n").unwrap();
        run_git(root, &["add", "sub/b.txt"]);
        run_git(root, &["commit", "-q", "-m", "add sub/b.txt"]);
        let c2 = run_git(root, &["rev-parse", "HEAD"]);
        // Override repo-local `core.abbrev = 40` (as configured by ABFS) so displayed
        // short hashes remain 8 characters.
        run_git(root, &["config", "core.abbrev", "40"]);

        // Clean repo: no [Local changes] row.
        let clean = load_git_log(root, None).unwrap();
        assert_eq!(clean.commit_count, 2);
        assert!(!clean.rows.iter().any(|r| matches!(r, GitLogRow::LocalChanges)));
        match clean.rows.first() {
            Some(GitLogRow::Commit(commit)) => {
                assert_eq!(commit.short_hash, &c2[..8]);
                assert_eq!(commit.full_hash, c2);
            }
            other => panic!("expected Commit row, got {other:?}"),
        }

        // Subdir filter limits commits to those touching `sub`.
        let sub_only = load_git_log(root, Some(Path::new("sub"))).unwrap();
        assert_eq!(sub_only.commit_count, 1);

        // Dirty repo: [Local changes] appears at the top.
        fs::write(root.join("a.txt"), "modified\n").unwrap();
        let dirty = load_git_log(root, None).unwrap();
        assert!(matches!(dirty.rows.first(), Some(GitLogRow::LocalChanges)));

        // Single root commit uses EMPTY_TREE_SHA..c1.
        let t1 = DiffTarget::Commit {
            full_hash: c1.clone(),
            short_hash: c1[..7].to_owned(),
        };
        let t2 = DiffTarget::Commit {
            full_hash: c2.clone(),
            short_hash: c2[..7].to_owned(),
        };
        let root_req = build_diff_request_for_targets(root, None, &t1).unwrap();
        assert!(matches!(
            root_req.left,
            GitSide::Tree { ref rev, .. } if rev == EMPTY_TREE_SHA
        ));

        // Two-commit inclusive range works in either base/current order (including equal timestamps).
        for (base, cur) in [(&t2, &t1), (&t1, &t2)] {
            let range_req = build_diff_request_for_targets(root, Some(base), cur).unwrap();
            assert!(matches!(
                range_req.left,
                GitSide::Tree { ref rev, .. } if rev == EMPTY_TREE_SHA
            ));
            assert!(matches!(
                range_req.right,
                GitSide::Tree { ref rev, .. } if rev.starts_with(&c2[..7]) || rev == &c2
            ));
        }

        // Commit + LocalChanges includes untracked against worktree.
        let wt_req =
            build_diff_request_for_targets(root, Some(&t2), &DiffTarget::LocalChanges).unwrap();
        assert!(wt_req.right.is_worktree());

        // Streaming loader emits Meta, CommitsBatch, and Done.
        let handle = spawn_git_log_stream(crate::RepaintNotifier::new(), root.to_path_buf(), None);
        let mut saw_dirty = false;
        let mut streamed_commits = 0usize;
        let mut saw_done = false;
        while let Ok(ev) = handle.rx.recv() {
            match ev {
                GitLogEvent::Meta { main_dirty, .. } => saw_dirty = main_dirty,
                GitLogEvent::CommitsBatch(batch) => streamed_commits += batch.len(),
                GitLogEvent::Done { .. } => {
                    saw_done = true;
                    break;
                }
                GitLogEvent::Error(err) => panic!("unexpected stream error: {err}"),
                GitLogEvent::GraphBatch(_) => panic!("unexpected GraphBatch in standard mode"),
                GitLogEvent::LocalBranchesReplace { .. } => {
                    panic!("unexpected LocalBranchesReplace in standard mode")
                }
                GitLogEvent::UpstreamBases(_) | GitLogEvent::Editability(_) => {}
            }
        }
        assert!(saw_dirty);
        assert_eq!(streamed_commits, 2);
        assert!(saw_done);
    }

    #[test]
    fn strip_commit_message_comments_removes_comments_and_blank_edges() {
        let raw = "\n# header comment\nFix bug\n\nBody line\n# trailing comment\n\n";
        assert_eq!(strip_commit_message_comments(raw), "Fix bug\n\nBody line\n");
        assert_eq!(strip_commit_message_comments("# only comments\n  \n"), "");
    }

    #[test]
    fn inject_and_amend_work_on_head_and_earlier_commits() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        run_git(root, &["init", "-q"]);
        fs::write(root.join("a.txt"), "v1\n").unwrap();
        run_git(root, &["add", "a.txt"]);
        run_git(root, &["commit", "-q", "-m", "first commit"]);
        let c1 = run_git(root, &["rev-parse", "HEAD"]);

        fs::write(root.join("b.txt"), "b1\n").unwrap();
        run_git(root, &["add", "b.txt"]);
        run_git(root, &["commit", "-q", "-m", "second commit"]);

        // Dirty two files, inject only a.txt into c1 (root commit).
        fs::write(root.join("a.txt"), "v2\n").unwrap();
        fs::write(root.join("c.txt"), "untracked\n").unwrap();
        let dirty = list_dirty_files(root).unwrap();
        assert_eq!(dirty.len(), 2);
        let only_a: Vec<DirtyFileItem> = dirty
            .into_iter()
            .filter(|d| d.path == Path::new("a.txt"))
            .collect();
        inject_files_into_commit(root, &c1, &only_a).unwrap();

        // c.txt should still be untracked, while the root commit now has v2.
        let remaining = list_dirty_files(root).unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].path, Path::new("c.txt"));
        let new_root = run_git(root, &["rev-list", "--max-parents=0", "HEAD"]);
        assert_eq!(run_git(root, &["show", &format!("{new_root}:a.txt")]), "v2");

        // Amend message on non-HEAD (root) commit.
        amend_commit_message(root, &new_root, "reworded first\n# ignored\n").unwrap();
        let reworded_root = run_git(root, &["rev-list", "--max-parents=0", "HEAD"]);
        assert_eq!(
            run_git(root, &["log", "-1", "--format=%s", &reworded_root]),
            "reworded first"
        );

        // Amend message on HEAD commit.
        let head = run_git(root, &["rev-parse", "HEAD"]);
        amend_commit_message(root, &head, "reworded second\n").unwrap();
        assert_eq!(
            run_git(root, &["log", "-1", "--format=%s", "HEAD"]),
            "reworded second"
        );
    }

    #[test]
    fn inject_streaming_captures_stdout_and_stderr_on_rebase_conflict() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        run_git(root, &["init", "-q"]);
        fs::write(root.join("a.txt"), "base\n").unwrap();
        run_git(root, &["add", "a.txt"]);
        run_git(root, &["commit", "-q", "-m", "first"]);
        let c1 = run_git(root, &["rev-parse", "HEAD"]);

        fs::write(root.join("a.txt"), "second\n").unwrap();
        run_git(root, &["add", "a.txt"]);
        run_git(root, &["commit", "-q", "-m", "second"]);

        // Injecting a conflicting change into c1 forces a rebase conflict when replaying c2.
        fs::write(root.join("a.txt"), "conflicting\n").unwrap();
        let dirty = list_dirty_files(root).unwrap();
        let log = Mutex::new(String::new());
        let cancel = LfsCancelToken::new();
        let res = inject_files_into_commit_streaming(
            root,
            &c1,
            &dirty,
            &|chunk| {
                log.lock().unwrap().push_str(&chunk);
            },
            &cancel,
        );
        assert!(
            matches!(res, GitLogMutationOutcome::Failed(_)),
            "expected rebase conflict error, got {res:?}"
        );
        let full_log = log.into_inner().unwrap();
        assert!(full_log.contains("$ git add -- a.txt"), "log:\n{full_log}");
        assert!(
            full_log.contains(&format!("$ git commit --fixup={c1}")),
            "log:\n{full_log}"
        );
        assert!(
            full_log.contains("$ git -c rebase.abbreviateCommands=false rebase -i"),
            "log:\n{full_log}"
        );
        assert!(
            full_log.contains("CONFLICT"),
            "expected stdout CONFLICT details in streamed log:\n{full_log}"
        );
        assert!(
            full_log.contains("[git rebase failed (exit code"),
            "expected exit code marker in streamed log:\n{full_log}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn amend_streaming_captures_both_stdout_and_stderr_from_failing_hook() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        run_git(root, &["init", "-q"]);
        fs::write(root.join("a.txt"), "v1\n").unwrap();
        run_git(root, &["add", "a.txt"]);
        run_git(root, &["commit", "-q", "-m", "initial"]);
        let head = run_git(root, &["rev-parse", "HEAD"]);

        let hook_path = root.join(".git/hooks/commit-msg");
        fs::write(
            &hook_path,
            "#!/bin/sh\necho 'hook-stdout-line'\necho 'hook-stderr-line' >&2\nexit 1\n",
        )
        .unwrap();
        fs::set_permissions(&hook_path, fs::Permissions::from_mode(0o755)).unwrap();

        let log = Mutex::new(String::new());
        let cancel = LfsCancelToken::new();
        let res = amend_commit_message_streaming(
            root,
            &head,
            "updated message\n",
            &|chunk| {
                log.lock().unwrap().push_str(&chunk);
            },
            &cancel,
        );
        assert!(
            matches!(res, GitLogMutationOutcome::Failed(_)),
            "expected commit-msg hook failure, got {res:?}"
        );
        let full_log = log.into_inner().unwrap();
        assert!(
            full_log.contains("$ git commit --amend --only --cleanup=whitespace -F"),
            "log:\n{full_log}"
        );
        assert!(
            full_log.contains("hook-stdout-line"),
            "expected hook stdout in streamed log:\n{full_log}"
        );
        assert!(
            full_log.contains("hook-stderr-line"),
            "expected hook stderr in streamed log:\n{full_log}"
        );
        assert!(
            full_log.contains("[git commit --amend failed (exit code 1)]"),
            "log:\n{full_log}"
        );
    }

    #[test]
    fn stream_pipe_lines_handles_cr_crlf_utf8_boundaries_and_log_formatting() {
        // Test bare \r, \r\n, multi-byte UTF-8 split across MAX_STREAM_CHUNK_BYTES,
        // and trailing text without newline followed by emit_line.
        let mut payload = Vec::new();
        payload.extend_from_slice(b"10%\r50%\r100%\r\n");
        let pad_len = MAX_STREAM_CHUNK_BYTES - 1;
        payload.extend(std::iter::repeat_n(b'x', pad_len));
        // 4-byte UTF-8 character straddling the MAX_STREAM_CHUNK_BYTES boundary.
        payload.extend_from_slice("🚀".as_bytes());
        payload.extend_from_slice(b"tail");

        let chunks = Mutex::new(Vec::new());
        let emit = |chunk| {
            chunks.lock().unwrap().push(chunk);
        };
        let sink = MutationLogSink::new(&emit);
        stream_pipe_lines(std::io::Cursor::new(payload), |text, at_line_start| {
            sink.emit_subprocess_chunk(text, at_line_start);
        });
        sink.emit_line("[done]");

        let chunks = chunks.into_inner().unwrap();
        assert_eq!(chunks[0], "10%\n");
        assert_eq!(chunks[1], "50%\n");
        assert_eq!(chunks[2], "100%\n");
        let combined: String = chunks.into_iter().collect();
        assert!(
            combined.contains("🚀tail\n[done]\n"),
            "split UTF-8 char and trailing newline boundary should stay intact"
        );
        assert!(
            !combined.contains('\u{FFFD}'),
            "valid split UTF-8 must not produce replacement chars"
        );

        let mut cmd = git_command(Path::new("/tmp/some repo"));
        cmd.args(["add", "--", "plain.txt", "file with spaces.txt", "it's.txt"]);
        assert_eq!(
            format_git_command_for_log(&cmd),
            "$ git add -- plain.txt 'file with spaces.txt' 'it'\\''s.txt'"
        );
    }

    #[test]
    fn amend_streaming_reword_on_earlier_commit_streams_rebase_command() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        run_git(root, &["init", "-q"]);
        fs::write(root.join("a.txt"), "v1\n").unwrap();
        run_git(root, &["add", "a.txt"]);
        run_git(root, &["commit", "-q", "-m", "first"]);
        let c1 = run_git(root, &["rev-parse", "HEAD"]);

        fs::write(root.join("b.txt"), "v2\n").unwrap();
        run_git(root, &["add", "b.txt"]);
        run_git(root, &["commit", "-q", "-m", "second"]);

        let log = Mutex::new(String::new());
        let cancel = LfsCancelToken::new();
        let res = amend_commit_message_streaming(
            root,
            &c1,
            "reworded earlier\n",
            &|chunk| {
                log.lock().unwrap().push_str(&chunk);
            },
            &cancel,
        );
        assert!(
            matches!(
                res,
                GitLogMutationOutcome::Succeeded {
                    has_warnings: false,
                    ..
                }
            ),
            "expected clean success, got {res:?}"
        );
        let full_log = log.into_inner().unwrap();
        assert!(
            full_log.contains(
                "$ git -c rebase.abbreviateCommands=false -c commit.cleanup=whitespace rebase -i"
            ),
            "log:\n{full_log}"
        );
        let new_root = run_git(root, &["rev-list", "--max-parents=0", "HEAD"]);
        assert_eq!(
            run_git(root, &["log", "-1", "--format=%s", &new_root]),
            "reworded earlier"
        );
    }

    #[test]
    fn inject_handles_staged_rename_modified_rename_and_staged_deletion() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        run_git(root, &["init", "-q"]);
        fs::write(root.join("a.txt"), "alpha\n").unwrap();
        fs::write(root.join("c.txt"), "charlie\n").unwrap();
        fs::write(root.join("e.txt"), "echo\n").unwrap();
        run_git(root, &["add", "a.txt", "c.txt", "e.txt"]);
        run_git(root, &["commit", "-q", "-m", "first"]);
        let c1 = run_git(root, &["rev-parse", "HEAD"]);

        fs::write(root.join("later.txt"), "later\n").unwrap();
        run_git(root, &["add", "later.txt"]);
        run_git(root, &["commit", "-q", "-m", "second"]);

        // Stage a clean rename (`R `), a rename with an unstaged edit (`RM`),
        // and a staged deletion (`D `).
        run_git(root, &["mv", "a.txt", "b.txt"]);
        run_git(root, &["mv", "c.txt", "d.txt"]);
        fs::write(root.join("d.txt"), "charlie-edited\n").unwrap();
        run_git(root, &["rm", "-q", "e.txt"]);

        let dirty = list_dirty_files(root).unwrap();
        assert_eq!(dirty.len(), 3, "unexpected dirty items: {dirty:?}");
        inject_files_into_commit(root, &c1, &dirty).unwrap();

        assert!(run_git(root, &["status", "--porcelain"]).is_empty());
        let new_root = run_git(root, &["rev-list", "--max-parents=0", "HEAD"]);
        let files_in_root = run_git(root, &["ls-tree", "--name-only", &new_root]);
        assert!(!files_in_root.contains("a.txt"));
        assert!(files_in_root.contains("b.txt"));
        assert!(!files_in_root.contains("c.txt"));
        assert!(files_in_root.contains("d.txt"));
        assert!(!files_in_root.contains("e.txt"));
        assert_eq!(
            run_git(root, &["show", &format!("{new_root}:d.txt")]),
            "charlie-edited"
        );
    }

    #[test]
    fn inject_and_amend_refuse_merge_commits_in_rebase_range() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        run_git(root, &["init", "-q"]);
        fs::write(root.join("base.txt"), "v1\n").unwrap();
        run_git(root, &["add", "base.txt"]);
        run_git(root, &["commit", "-q", "-m", "base"]);
        let base = run_git(root, &["rev-parse", "HEAD"]);

        run_git(root, &["checkout", "-q", "-b", "side"]);
        fs::write(root.join("side.txt"), "side\n").unwrap();
        run_git(root, &["add", "side.txt"]);
        run_git(root, &["commit", "-q", "-m", "side commit"]);

        run_git(root, &["checkout", "-q", "-"]);
        fs::write(root.join("main.txt"), "main\n").unwrap();
        run_git(root, &["add", "main.txt"]);
        run_git(root, &["commit", "-q", "-m", "main commit"]);

        run_git(root, &["merge", "-q", "--no-ff", "side", "-m", "merge side"]);
        let merge_hash = run_git(root, &["rev-parse", "HEAD"]);

        // Amending HEAD when HEAD is a merge commit uses `git commit --amend`,
        // which safely preserves both parents.
        amend_commit_message(root, &merge_hash, "reworded merge head\n").unwrap();
        let amended_merge = run_git(root, &["rev-parse", "HEAD"]);
        let parents = run_git(root, &["show", "-s", "--format=%P", &amended_merge]);
        assert_eq!(parents.split_whitespace().count(), 2);

        // Add one more commit above the merge so both `base` and `amended_merge`
        // require a rebase to rewrite.
        fs::write(root.join("after.txt"), "after\n").unwrap();
        run_git(root, &["add", "after.txt"]);
        run_git(root, &["commit", "-q", "-m", "after merge"]);
        let head_before = run_git(root, &["rev-parse", "HEAD"]);

        let amend_base = amend_commit_message(root, &base, "try reword base\n");
        assert!(amend_base.is_err());
        assert!(amend_base.unwrap_err().contains("merge commits"));

        let amend_merge = amend_commit_message(root, &amended_merge, "try reword merge\n");
        assert!(amend_merge.is_err());
        assert!(amend_merge.unwrap_err().contains("merge commits"));

        fs::write(root.join("dirty.txt"), "dirty\n").unwrap();
        let dirty = list_dirty_files(root).unwrap();
        let inject_base = inject_files_into_commit(root, &base, &dirty);
        assert!(inject_base.is_err());
        assert!(inject_base.unwrap_err().contains("merge commits"));

        let inject_merge = inject_files_into_commit(root, &amended_merge, &dirty);
        assert!(inject_merge.is_err());
        assert!(inject_merge.unwrap_err().contains("merge commits"));

        // History must remain completely untouched.
        assert_eq!(run_git(root, &["rev-parse", "HEAD"]), head_before);
    }

    #[test]
    fn inject_leaves_unrelated_squash_and_fixup_commits_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        run_git(root, &["init", "-q"]);
        fs::write(root.join("a.txt"), "v1\n").unwrap();
        run_git(root, &["add", "a.txt"]);
        run_git(root, &["commit", "-q", "-m", "target commit"]);
        let c1 = run_git(root, &["rev-parse", "HEAD"]);

        fs::write(root.join("b.txt"), "v1\n").unwrap();
        run_git(root, &["add", "b.txt"]);
        run_git(root, &["commit", "-q", "-m", "middle commit"]);
        let c2 = run_git(root, &["rev-parse", "HEAD"]);

        // Create both an unrelated `squash!` commit and an unrelated `fixup!` commit.
        fs::write(root.join("b.txt"), "v2\n").unwrap();
        run_git(root, &["add", "b.txt"]);
        run_git(root, &["commit", "-q", &format!("--squash={c2}"), "-m", "wip squash"]);

        fs::write(root.join("b.txt"), "v3\n").unwrap();
        run_git(root, &["add", "b.txt"]);
        run_git(root, &["commit", "-q", &format!("--fixup={c2}")]);

        // Inject a new file into c1; unrelated squash!/fixup! commits must not be
        // autosquashed (and must never hang waiting on GIT_EDITOR).
        fs::write(root.join("a.txt"), "v1-injected\n").unwrap();
        let dirty = list_dirty_files(root).unwrap();
        inject_files_into_commit(root, &c1, &dirty).unwrap();

        let subjects = run_git(root, &["log", "--format=%s"]);
        let lines: Vec<&str> = subjects.lines().collect();
        assert_eq!(
            lines,
            vec![
                "fixup! middle commit",
                "squash! middle commit",
                "middle commit",
                "target commit",
            ]
        );
        let new_root = run_git(root, &["rev-list", "--max-parents=0", "HEAD"]);
        assert_eq!(
            run_git(root, &["show", &format!("{new_root}:a.txt")]),
            "v1-injected"
        );
    }

    #[test]
    fn amend_strips_hash_lines_but_preserves_custom_comment_char() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        run_git(root, &["init", "-q"]);
        run_git(root, &["config", "core.commentChar", ";"]);
        fs::write(root.join("a.txt"), "v1\n").unwrap();
        run_git(root, &["add", "a.txt"]);
        run_git(root, &["commit", "-q", "-m", "first"]);
        let c1 = run_git(root, &["rev-parse", "HEAD"]);

        fs::write(root.join("b.txt"), "v2\n").unwrap();
        run_git(root, &["add", "b.txt"]);
        run_git(root, &["commit", "-q", "-m", "second"]);
        let c2 = run_git(root, &["rev-parse", "HEAD"]);

        let msg = "Subject\n\n# ignored comment\n; keep semicolon line\n";
        amend_commit_message(root, &c2, msg).unwrap();
        assert_eq!(
            run_git(root, &["log", "-1", "--format=%B", "HEAD"]),
            "Subject\n\n; keep semicolon line"
        );

        amend_commit_message(root, &c1, msg).unwrap();
        let new_root = run_git(root, &["rev-list", "--max-parents=0", "HEAD"]);
        assert_eq!(
            run_git(root, &["log", "-1", "--format=%B", &new_root]),
            "Subject\n\n; keep semicolon line"
        );
    }

    #[cfg(unix)]
    #[test]
    fn streaming_mutation_can_be_cancelled_when_hook_hangs() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        run_git(root, &["init", "-q"]);
        fs::write(root.join("a.txt"), "v1\n").unwrap();
        run_git(root, &["add", "a.txt"]);
        run_git(root, &["commit", "-q", "-m", "initial"]);
        let head = run_git(root, &["rev-parse", "HEAD"]);

        let hook_path = root.join(".git/hooks/commit-msg");
        fs::write(&hook_path, "#!/bin/sh\necho 'hook-started'\nsleep 60\n").unwrap();
        fs::set_permissions(&hook_path, fs::Permissions::from_mode(0o755)).unwrap();

        let handle = spawn_amend_commit_message(
            crate::RepaintNotifier::new(),
            root.to_path_buf(),
            head,
            "updated message\n".into(),
        );

        let started = Instant::now();
        let mut cancel_started = None;
        let mut final_outcome = None;
        while started.elapsed() < Duration::from_secs(15) {
            let drain = handle.drain_pending();
            for chunk in drain.chunks {
                if cancel_started.is_none() && chunk.contains("hook-started") {
                    cancel_started = Some(Instant::now());
                    handle.cancel();
                }
            }
            if let Some(outcome) = drain.outcome {
                final_outcome = Some(outcome);
                break;
            }
            if drain.disconnected {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let cancel_started =
            cancel_started.expect("hook should have started before cancellation");
        assert!(
            matches!(final_outcome, Some(GitLogMutationOutcome::Cancelled(_))),
            "expected Cancelled outcome, got {final_outcome:?}"
        );
        assert!(
            cancel_started.elapsed() < Duration::from_secs(5),
            "cancellation must terminate hanging hook promptly"
        );
    }

    #[cfg(unix)]
    #[test]
    fn streaming_mutation_flags_exit_zero_warnings() {
        use std::os::unix::fs::PermissionsExt;

        assert!(line_indicates_git_warning("warning: something went wrong"));
        assert!(line_indicates_git_warning(
            "Applying autostash resulted in conflicts."
        ));
        assert!(line_indicates_git_warning(
            "Your changes are safe in the stash."
        ));
        assert!(line_indicates_git_warning(
            "CONFLICT (content): Merge conflict in foo.rs"
        ));
        assert!(!line_indicates_git_warning("Created autostash: 1234567"));
        assert!(!line_indicates_git_warning("Applied autostash."));
        assert!(!line_indicates_git_warning(
            "[main abc1234] Fix warning: typo"
        ));

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        run_git(root, &["init", "-q"]);
        fs::write(root.join("a.txt"), "v1\n").unwrap();
        run_git(root, &["add", "a.txt"]);
        run_git(root, &["commit", "-q", "-m", "initial"]);
        let head = run_git(root, &["rev-parse", "HEAD"]);

        let hook_path = root.join(".git/hooks/commit-msg");
        fs::write(
            &hook_path,
            "#!/bin/sh\necho 'warning: trailing whitespace' >&2\nexit 0\n",
        )
        .unwrap();
        fs::set_permissions(&hook_path, fs::Permissions::from_mode(0o755)).unwrap();

        let cancel = LfsCancelToken::new();
        let outcome = amend_commit_message_streaming(root, &head, "updated\n", &|_| {}, &cancel);
        assert!(
            matches!(
                outcome,
                GitLogMutationOutcome::Succeeded {
                    has_warnings: true,
                    ..
                }
            ),
            "expected Succeeded with has_warnings=true, got {outcome:?}"
        );
    }

    #[test]
    fn collect_inject_paths_handles_copies_renames_and_staged_deletions() {
        let items = vec![
            DirtyFileItem {
                status_xy: "C ".into(),
                path: PathBuf::from("copy.txt"),
                orig_path: Some(PathBuf::from("orig.txt")),
                is_untracked: false,
            },
            DirtyFileItem {
                status_xy: "R ".into(),
                path: PathBuf::from("new_name.txt"),
                orig_path: Some(PathBuf::from("old_name.txt")),
                is_untracked: false,
            },
            DirtyFileItem {
                status_xy: "D ".into(),
                path: PathBuf::from("removed.txt"),
                orig_path: None,
                is_untracked: false,
            },
            DirtyFileItem {
                status_xy: "RM".into(),
                path: PathBuf::from("ren_mod.txt"),
                orig_path: Some(PathBuf::from("ren_src.txt")),
                is_untracked: false,
            },
        ];
        let (add_paths, commit_paths) = collect_inject_paths(&items);
        assert_eq!(add_paths, vec![Path::new("ren_mod.txt")]);
        assert_eq!(
            commit_paths,
            vec![
                Path::new("copy.txt"),
                Path::new("new_name.txt"),
                Path::new("old_name.txt"),
                Path::new("removed.txt"),
                Path::new("ren_mod.txt"),
                Path::new("ren_src.txt"),
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn streaming_mutation_does_not_hang_when_detached_grandchild_holds_pipes_open() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        run_git(root, &["init", "-q"]);
        fs::write(root.join("a.txt"), "v1\n").unwrap();
        run_git(root, &["add", "a.txt"]);
        run_git(root, &["commit", "-q", "-m", "initial"]);
        let head = run_git(root, &["rev-parse", "HEAD"]);

        // Hook spawns a background sleeper inheriting stdout/stderr and exits immediately.
        let hook_path = root.join(".git/hooks/commit-msg");
        fs::write(&hook_path, "#!/bin/sh\necho 'hook-done'\nsleep 15 &\nexit 0\n").unwrap();
        fs::set_permissions(&hook_path, fs::Permissions::from_mode(0o755)).unwrap();

        let started = Instant::now();
        let cancel = LfsCancelToken::new();
        let outcome = amend_commit_message_streaming(root, &head, "updated\n", &|_| {}, &cancel);
        assert!(
            matches!(
                outcome,
                GitLogMutationOutcome::Succeeded {
                    has_warnings: false,
                    ..
                }
            ),
            "expected Succeeded, got {outcome:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "bounded pipe drain should prevent hanging on background pipe holder (took {:?})",
            started.elapsed()
        );
    }

    #[test]
    fn remote_guard_covers_unconfigured_upstream_detached_head_and_invalid_hashes() {
        let remote_dir = tempfile::tempdir().unwrap();
        run_git(remote_dir.path(), &["init", "-q", "--bare"]);

        let work_dir = tempfile::tempdir().unwrap();
        let root = work_dir.path();
        run_git(root, &["init", "-q", "-b", "main"]);
        fs::write(root.join("a.txt"), "v1\n").unwrap();
        run_git(root, &["add", "a.txt"]);
        run_git(root, &["commit", "-q", "-m", "shared base"]);
        let shared_hash = run_git(root, &["rev-parse", "HEAD"]);

        run_git(
            root,
            &["remote", "add", "origin", remote_dir.path().to_str().unwrap()],
        );
        run_git(root, &["push", "-q", "-u", "origin", "main"]);
        assert_eq!(check_commit_on_remote(root, &shared_hash), Ok(true));

        // Branching off `main` without `-u` leaves `@{u}` unset; commits on `origin/main`
        // must still be blocked while new local commits remain rewriteable.
        run_git(root, &["checkout", "-q", "-b", "feature-no-upstream"]);
        fs::write(root.join("local.txt"), "local\n").unwrap();
        run_git(root, &["add", "local.txt"]);
        run_git(root, &["commit", "-q", "-m", "local feature"]);
        let local_hash = run_git(root, &["rev-parse", "HEAD"]);

        assert_eq!(check_commit_on_remote(root, &shared_hash), Ok(true));
        assert!(is_commit_on_remote(root, &shared_hash));
        assert_eq!(check_commit_on_remote(root, &local_hash), Ok(false));
        assert!(!is_commit_on_remote(root, &local_hash));

        // Detached HEAD (matching submodules) also lacks `@{u}` and must protect remote commits.
        run_git(root, &["checkout", "-q", "--detach", &local_hash]);
        assert_eq!(check_commit_on_remote(root, &shared_hash), Ok(true));
        assert_eq!(check_commit_on_remote(root, &local_hash), Ok(false));

        // Even when a feature branch has its own `@{u}` (`origin/tracked-feat`), commits on
        // `origin/main` that are not ancestors of `@{u}` (e.g. after rebasing onto a newer
        // `origin/main` before pushing) must still be protected by `--not --remotes`.
        run_git(root, &["checkout", "-q", "main"]);
        fs::write(root.join("m2.txt"), "m2\n").unwrap();
        run_git(root, &["add", "m2.txt"]);
        run_git(root, &["commit", "-q", "-m", "main second"]);
        let main_m2 = run_git(root, &["rev-parse", "HEAD"]);
        run_git(root, &["push", "-q", "origin", "main"]);

        run_git(root, &["checkout", "-q", "-b", "tracked-feat", &shared_hash]);
        fs::write(root.join("feat.txt"), "f1\n").unwrap();
        run_git(root, &["add", "feat.txt"]);
        run_git(root, &["commit", "-q", "-m", "feat first"]);
        run_git(root, &["push", "-q", "-u", "origin", "tracked-feat"]);
        run_git(root, &["rebase", "-q", "origin/main"]);
        let rebased_feat = run_git(root, &["rev-parse", "HEAD"]);
        assert_eq!(check_commit_on_remote(root, &main_m2), Ok(true));
        assert_eq!(check_commit_on_remote(root, &rebased_feat), Ok(false));

        // Corrupt/non-existent commit hashes fail closed instead of returning `false`.
        assert!(check_commit_on_remote(root, "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef").is_err());
        assert!(is_commit_on_remote(
            root,
            "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef"
        ));
    }

    #[test]
    fn inject_protects_ad_entries_active_rebases_merge_head_and_unselected_staged_work() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        run_git(root, &["init", "-q"]);
        fs::write(root.join("a.txt"), "v1\n").unwrap();
        fs::write(root.join("staged.txt"), "s1\n").unwrap();
        run_git(root, &["add", "a.txt", "staged.txt"]);
        run_git(root, &["commit", "-q", "-m", "first"]);
        let c1 = run_git(root, &["rev-parse", "HEAD"]);

        fs::write(root.join("b.txt"), "b1\n").unwrap();
        run_git(root, &["add", "b.txt"]);
        run_git(root, &["commit", "-q", "-m", "second"]);

        // 1. `AD` (staged new file deleted from worktree) is rejected without wiping `.git/index`.
        fs::write(root.join("only_in_index.txt"), "precious-staged-content\n").unwrap();
        run_git(root, &["add", "only_in_index.txt"]);
        fs::remove_file(root.join("only_in_index.txt")).unwrap();
        let ad_items: Vec<DirtyFileItem> = list_dirty_files(root)
            .unwrap()
            .into_iter()
            .filter(|d| d.path == Path::new("only_in_index.txt"))
            .collect();
        assert_eq!(ad_items.len(), 1);
        assert_eq!(ad_items[0].status_xy, "AD");
        let ad_err = inject_files_into_commit(root, &c1, &ad_items).unwrap_err();
        assert!(ad_err.contains("staged in the index"), "err: {ad_err}");
        assert_eq!(
            run_git(root, &["show", ":only_in_index.txt"]),
            "precious-staged-content"
        );
        run_git(root, &["rm", "-q", "--cached", "only_in_index.txt"]);

        // 2. Unselected staged changes remain staged (`M  staged.txt`) across Inject into an older commit
        // AND across Amend on an older commit, even when `diff.noprefix = true` is configured.
        run_git(root, &["config", "diff.noprefix", "true"]);
        fs::write(root.join("staged.txt"), "s2-staged\n").unwrap();
        run_git(root, &["add", "staged.txt"]);
        fs::write(root.join("a.txt"), "v2-injected\n").unwrap();
        let only_a: Vec<DirtyFileItem> = list_dirty_files(root)
            .unwrap()
            .into_iter()
            .filter(|d| d.path == Path::new("a.txt"))
            .collect();
        inject_files_into_commit(root, &c1, &only_a).unwrap();
        assert_eq!(
            run_git(root, &["status", "--porcelain=v1"]),
            "M  staged.txt"
        );

        let new_c1 = run_git(root, &["rev-list", "--max-parents=0", "HEAD"]);
        amend_commit_message(root, &new_c1, "first-reworded\n").unwrap();
        assert_eq!(
            run_git(root, &["status", "--porcelain=v1"]),
            "M  staged.txt"
        );

        // 3. Failing `pre-commit` and `pre-rebase` hooks roll back `.git/index` and any
        // temporary `fixup!` commit so neither HEAD nor staged hunks are left altered.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let steady_c1 = run_git(root, &["rev-list", "--max-parents=0", "HEAD"]);
            let steady_head = run_git(root, &["rev-parse", "HEAD"]);

            // 3a. `pre-commit` rejects `git commit --fixup` after `git add` staged `a.txt` + `untracked.txt`;
            // `.git/index` must roll back to `M  staged.txt` only.
            let pre_commit = root.join(".git/hooks/pre-commit");
            fs::write(&pre_commit, "#!/bin/sh\nexit 1\n").unwrap();
            fs::set_permissions(&pre_commit, fs::Permissions::from_mode(0o755)).unwrap();

            fs::write(root.join("a.txt"), "v3-attempt\n").unwrap();
            fs::write(root.join("untracked_tmp.txt"), "u\n").unwrap();
            let attempt_items: Vec<DirtyFileItem> = list_dirty_files(root)
                .unwrap()
                .into_iter()
                .filter(|d| {
                    d.path == Path::new("a.txt") || d.path == Path::new("untracked_tmp.txt")
                })
                .collect();
            assert!(inject_files_into_commit(root, &steady_c1, &attempt_items).is_err());
            assert_eq!(run_git(root, &["rev-parse", "HEAD"]), steady_head);
            assert_eq!(
                run_git(root, &["diff", "--cached", "--name-only"]),
                "staged.txt",
                "failed git commit --fixup must restore original staged index"
            );
            fs::remove_file(&pre_commit).unwrap();

            // 3b. `pre-rebase` rejects `git rebase` after `git commit --fixup` already advanced HEAD;
            // the temporary fixup commit and `.git/index` must both be rolled back.
            let pre_rebase = root.join(".git/hooks/pre-rebase");
            fs::write(&pre_rebase, "#!/bin/sh\nexit 1\n").unwrap();
            fs::set_permissions(&pre_rebase, fs::Permissions::from_mode(0o755)).unwrap();

            assert!(inject_files_into_commit(root, &steady_c1, &attempt_items).is_err());
            assert_eq!(
                run_git(root, &["rev-parse", "HEAD"]),
                steady_head,
                "temporary fixup commit must be rolled back when rebase aborts pre-flight"
            );
            assert_eq!(
                run_git(root, &["diff", "--cached", "--name-only"]),
                "staged.txt",
                "staged index must be restored on pre-rebase rollback"
            );
            assert_eq!(run_git(root, &["show", ":staged.txt"]), "s2-staged");
            fs::remove_file(&pre_rebase).unwrap();
            fs::remove_file(root.join("untracked_tmp.txt")).unwrap();
            fs::write(root.join("a.txt"), "v2-injected\n").unwrap();
        }

        // 4. Injecting into HEAD when HEAD is a merge commit succeeds via `git commit --amend --no-edit`
        // while keeping unrelated staged changes staged.
        run_git(root, &["reset", "--hard", "-q", "HEAD"]);
        run_git(root, &["checkout", "-q", "-b", "side-branch"]);
        fs::write(root.join("side.txt"), "side\n").unwrap();
        run_git(root, &["add", "side.txt"]);
        run_git(root, &["commit", "-q", "-m", "side"]);
        run_git(root, &["checkout", "-q", "-"]);
        fs::write(root.join("main_only.txt"), "main\n").unwrap();
        run_git(root, &["add", "main_only.txt"]);
        run_git(root, &["commit", "-q", "-m", "main"]);
        run_git(root, &["merge", "-q", "--no-ff", "side-branch", "-m", "merge commit"]);
        let merge_head = run_git(root, &["rev-parse", "HEAD"]);

        fs::write(root.join("staged.txt"), "keep-staged-on-merge\n").unwrap();
        run_git(root, &["add", "staged.txt"]);
        fs::write(root.join("main_only.txt"), "main-injected\n").unwrap();
        let merge_inject: Vec<DirtyFileItem> = list_dirty_files(root)
            .unwrap()
            .into_iter()
            .filter(|d| d.path == Path::new("main_only.txt"))
            .collect();
        inject_files_into_commit(root, &merge_head, &merge_inject).unwrap();
        let parents = run_git(root, &["show", "-s", "--format=%P", "HEAD"]);
        assert_eq!(parents.split_whitespace().count(), 2);
        assert_eq!(run_git(root, &["show", "HEAD:main_only.txt"]), "main-injected");
        assert_eq!(
            run_git(root, &["status", "--porcelain=v1"]),
            "M  staged.txt"
        );

        // 5. Sentinel files (`MERGE_HEAD`, `rebase-merge`) block rewrites immediately.
        let merge_sentinel = resolve_git_path(root, "MERGE_HEAD").unwrap();
        fs::write(&merge_sentinel, format!("{merge_head}\n")).unwrap();
        assert!(check_repo_ready_for_rewrite(root).is_err());
        assert!(amend_commit_message(root, "HEAD", "blocked\n").is_err());
        fs::remove_file(&merge_sentinel).unwrap();
    }

    #[test]
    fn git_log_handles_literal_bracket_subdirs_and_decorate_config() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        run_git(root, &["init", "-q", "-b", "main"]);
        run_git(root, &["config", "log.decorate", "false"]);
        let route_dir = root.join("src").join("[slug]");
        fs::create_dir_all(&route_dir).unwrap();
        fs::write(route_dir.join("page.rs"), "v1\n").unwrap();
        run_git(root, &["add", "."]);
        run_git(root, &["commit", "-q", "-m", "add dynamic route"]);
        let head = run_git(root, &["rev-parse", "HEAD"]);
        run_git(root, &["update-ref", "refs/remotes/origin/main", &head]);

        let commits = load_commits(
            root,
            Some(Path::new("src/[slug]")),
            &HashSet::new(),
            50,
        )
        .unwrap();
        assert_eq!(commits.len(), 1);
        assert_eq!(commits[0].subject, "add dynamic route");
        assert!(
            commits[0]
                .branches
                .iter()
                .any(|b| b.name == "main" && !b.is_remote()),
            "expected --decorate=full to preserve local branch decorations even when log.decorate=false: {:?}",
            commits[0].branches
        );
        assert!(
            commits[0]
                .branches
                .iter()
                .any(|b| b.name == "origin/main" && b.is_remote()),
            "expected --decorate=full to classify remote-tracking refs: {:?}",
            commits[0].branches
        );
    }

    #[cfg(unix)]
    #[test]
    fn graceful_cancel_cleans_up_git_lock_and_escalates_past_sigterm_ignoring_hooks() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        run_git(root, &["init", "-q"]);
        fs::write(root.join("a.txt"), "v1\n").unwrap();
        run_git(root, &["add", "a.txt"]);
        run_git(root, &["commit", "-q", "-m", "initial"]);
        let head = run_git(root, &["rev-parse", "HEAD"]);

        // Hook traps SIGTERM, writes its PID to disk, and sleeps, verifying that
        // `terminate_gracefully_and_clear` waits across `git`'s fast exit and escalates
        // to `SIGKILL` against the surviving process group member.
        let pid_file = root.join("hook.pid");
        let hook_path = root.join(".git/hooks/commit-msg");
        fs::write(
            &hook_path,
            format!(
                "#!/bin/sh\ntrap '' TERM\necho $$ > '{}'\necho 'hook-ignoring-term'\nexec sleep 60\n",
                pid_file.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&hook_path, fs::Permissions::from_mode(0o755)).unwrap();

        let handle = spawn_amend_commit_message(
            crate::RepaintNotifier::new(),
            root.to_path_buf(),
            head,
            "updated message\n".into(),
        );

        let started = Instant::now();
        let mut cancel_started = None;
        let mut final_outcome = None;
        while started.elapsed() < Duration::from_secs(15) {
            let drain = handle.drain_pending();
            for chunk in drain.chunks {
                if cancel_started.is_none() && chunk.contains("hook-ignoring-term") {
                    cancel_started = Some(Instant::now());
                    handle.cancel();
                }
            }
            if let Some(outcome) = drain.outcome {
                final_outcome = Some(outcome);
                break;
            }
            if drain.disconnected {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let cancel_started = cancel_started.expect("expected hook marker before cancel");
        assert!(matches!(
            final_outcome,
            Some(GitLogMutationOutcome::Cancelled(_))
        ));
        assert!(
            cancel_started.elapsed() < Duration::from_secs(5),
            "SIGKILL escalation should terminate SIGTERM-ignoring hook promptly (took {:?})",
            cancel_started.elapsed()
        );
        assert!(!root.join(".git/index.lock").exists());

        extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        let hook_pid: i32 = fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let terminated = unsafe { kill(hook_pid, 0) } == -1
            || fs::read_to_string(format!("/proc/{hook_pid}/stat"))
                .ok()
                .and_then(|s| s.rsplit_once(") ").map(|(_, rest)| rest.starts_with('Z')))
                .unwrap_or(false);
        assert!(
            terminated,
            "SIGTERM-ignoring hook grandchild must be terminated by SIGKILL escalation before Finished"
        );
    }

    #[test]
    fn inject_supports_large_batches_via_pathspec_from_file_and_guards_md_and_cached_rm() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        run_git(root, &["init", "-q"]);
        fs::write(root.join("tracked.txt"), "t1\n").unwrap();
        run_git(root, &["add", "tracked.txt"]);
        run_git(root, &["commit", "-q", "-m", "init"]);
        let head = run_git(root, &["rev-parse", "HEAD"]);

        // `MD` (staged edit deleted on disk) and `D ` (`git rm --cached` with file still on disk)
        // are both blocked so staged edits are not deleted and untracked disk files are not committed.
        fs::write(root.join("tracked.txt"), "staged-edit\n").unwrap();
        run_git(root, &["add", "tracked.txt"]);
        fs::remove_file(root.join("tracked.txt")).unwrap();
        let md_items = list_dirty_files(root).unwrap();
        assert_eq!(md_items[0].status_xy, "MD");
        assert!(!is_dirty_item_injectable(root, &md_items[0]));
        assert!(inject_files_into_commit(root, &head, &md_items).is_err());
        assert_eq!(run_git(root, &["show", ":tracked.txt"]), "staged-edit");
        run_git(root, &["checkout", "-q", "--", "tracked.txt"]);
        run_git(root, &["reset", "-q", "HEAD", "--", "tracked.txt"]);
        fs::write(root.join("tracked.txt"), "t1\n").unwrap();

        run_git(root, &["rm", "-q", "--cached", "tracked.txt"]);
        let d_only: Vec<DirtyFileItem> = list_dirty_files(root)
            .unwrap()
            .into_iter()
            .filter(|d| d.status_xy == "D ")
            .collect();
        assert_eq!(d_only.len(), 1);
        assert!(!is_dirty_item_injectable(root, &d_only[0]));
        assert!(inject_files_into_commit(root, &head, &d_only).is_err());
        run_git(root, &["add", "tracked.txt"]);

        // Create >200 dirty files (including `-leading.txt` and `[bracket].txt`) to exercise
        // `--pathspec-from-file` + `--pathspec-file-nul` + literal pathspecs.
        fs::write(root.join("-leading.txt"), "dash\n").unwrap();
        fs::write(root.join("[bracket].txt"), "brack\n").unwrap();
        for idx in 0..205 {
            fs::write(root.join(format!("bulk_{idx:03}.txt")), format!("{idx}\n")).unwrap();
        }
        let bulk_dirty = list_dirty_files(root).unwrap();
        assert!(bulk_dirty.len() > MAX_INLINE_ARGV_PATHS);
        inject_files_into_commit(root, &head, &bulk_dirty).unwrap();
        assert!(run_git(root, &["status", "--porcelain=v1"]).is_empty());
        assert_eq!(run_git(root, &["show", "HEAD:-leading.txt"]), "dash");
        assert_eq!(run_git(root, &["show", "HEAD:[bracket].txt"]), "brack");
        assert_eq!(run_git(root, &["show", "HEAD:bulk_204.txt"]), "204");
    }

    #[test]
    fn bounded_preview_helpers_handle_truncation_and_utf8_boundaries() {
        let (bytes, trunc) = read_bounded_bytes(std::io::Cursor::new(b"abcdef"), 6).unwrap();
        assert_eq!(bytes, b"abcdef");
        assert!(!trunc);

        let (bytes, trunc) = read_bounded_bytes(std::io::Cursor::new(b"abcdefg"), 6).unwrap();
        assert_eq!(bytes, b"abcdef");
        assert!(trunc);

        // Multi-byte UTF-8 boundary ("あ" is 3 bytes): truncating at 4 bytes backs up to 3.
        let s = "あいう".to_owned();
        let out = truncate_preview_string(s, 4);
        assert!(out.starts_with("あ\x1b[m"));
        assert!(out.contains("preview truncated"));

        // Strings within the limit are returned unchanged.
        assert_eq!(truncate_preview_string("short".into(), 10), "short");
    }

    #[test]
    fn spawn_prepare_inject_precomputes_injectable_flags_off_ui_thread() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        run_git(root, &["init", "-q"]);
        fs::write(root.join("a.txt"), "v1\n").unwrap();
        run_git(root, &["add", "a.txt"]);
        run_git(root, &["commit", "-q", "-m", "initial"]);
        let head = run_git(root, &["rev-parse", "HEAD"]);

        fs::write(root.join("a.txt"), "v2\n").unwrap();
        fs::write(root.join("new.txt"), "untracked\n").unwrap();

        let commit = GitLogCommit {
            full_hash: head.clone(),
            short_hash: head[..7].to_owned(),
            date: "2026-01-01".into(),
            author_email: "dev@example.com".into(),
            branches: vec![],
            is_upstream_base: false,
            subject: "initial".into(),
            graph_display: None,
            occurrence: 0,
        };
        let rx = spawn_prepare_inject(
            crate::RepaintNotifier::new(),
            root.to_path_buf(),
            commit,
        );
        let prepared = rx
            .rx
            .recv_timeout(Duration::from_secs(15))
            .expect("prepare_inject worker should respond")
            .expect("prepare_inject should succeed");
        assert_eq!(prepared.files.len(), 2);
        assert_eq!(prepared.injectable, vec![true, true]);
    }

    #[test]
    fn compute_commit_editability_distinguishes_local_pushed_and_merge_blocked_commits() {
        let cancel = LfsCancelToken::new();

        // 1. Non-repo fails closed (`Unknown`).
        let non_repo = tempfile::tempdir().unwrap();
        assert_eq!(
            compute_commit_editability(non_repo.path(), None, DEFAULT_MAX_COMMITS, &cancel),
            CommitEditability::Unknown
        );

        // 2. Pure local linear repo -> `AllEditable`.
        let local_dir = tempfile::tempdir().unwrap();
        let local = local_dir.path();
        run_git(local, &["init", "-q", "-b", "main"]);
        fs::write(local.join("a.txt"), "1\n").unwrap();
        run_git(local, &["add", "a.txt"]);
        run_git(local, &["commit", "-q", "-m", "c1"]);
        let c1 = run_git(local, &["rev-parse", "HEAD"]);
        fs::write(local.join("a.txt"), "2\n").unwrap();
        run_git(local, &["add", "a.txt"]);
        run_git(local, &["commit", "-q", "-m", "c2"]);
        let c2 = run_git(local, &["rev-parse", "HEAD"]);

        let ed_local = compute_commit_editability(local, None, DEFAULT_MAX_COMMITS, &cancel);
        assert_eq!(ed_local, CommitEditability::AllEditable);
        assert_eq!(ed_local.block_reason(&c1), None);
        assert_eq!(ed_local.block_reason(&c2), None);

        // 3. Pure local repo with merge HEAD -> HEAD editable, ancestors merge-blocked.
        run_git(local, &["checkout", "-q", "-b", "side", &c1]);
        fs::write(local.join("side.txt"), "s\n").unwrap();
        run_git(local, &["add", "side.txt"]);
        run_git(local, &["commit", "-q", "-m", "side commit"]);
        let side = run_git(local, &["rev-parse", "HEAD"]);
        run_git(local, &["checkout", "-q", "main"]);
        run_git(local, &["merge", "-q", "--no-ff", "side", "-m", "merge side"]);
        let merge_head = run_git(local, &["rev-parse", "HEAD"]);

        let ed_merge_head = compute_commit_editability(local, None, DEFAULT_MAX_COMMITS, &cancel);
        assert_eq!(ed_merge_head.block_reason(&merge_head), None);
        assert_eq!(
            ed_merge_head.block_reason(&c2),
            Some(CommitEditBlockReason::MergeInRebaseRange)
        );
        assert_eq!(
            ed_merge_head.block_reason(&side),
            Some(CommitEditBlockReason::MergeInRebaseRange)
        );
        assert_eq!(
            ed_merge_head.block_reason(&c1),
            Some(CommitEditBlockReason::MergeInRebaseRange)
        );

        // 4. Pure local repo with commit above merge -> top editable, merge and below blocked.
        fs::write(local.join("after.txt"), "after\n").unwrap();
        run_git(local, &["add", "after.txt"]);
        run_git(local, &["commit", "-q", "-m", "after merge"]);
        let after_merge = run_git(local, &["rev-parse", "HEAD"]);

        let ed_after = compute_commit_editability(local, None, DEFAULT_MAX_COMMITS, &cancel);
        assert_eq!(ed_after.block_reason(&after_merge), None);
        assert_eq!(
            ed_after.block_reason(&merge_head),
            Some(CommitEditBlockReason::MergeInRebaseRange)
        );
        assert_eq!(
            ed_after.block_reason(&c2),
            Some(CommitEditBlockReason::MergeInRebaseRange)
        );

        // `spawn_prepare_inject` also rejects merge-blocked commits up front.
        fs::write(local.join("after.txt"), "dirty\n").unwrap();
        let merge_commit = GitLogCommit {
            full_hash: merge_head.clone(),
            short_hash: merge_head[..7].to_owned(),
            date: "2026-01-01".into(),
            author_email: "dev@example.com".into(),
            branches: vec![],
            is_upstream_base: false,
            subject: "merge side".into(),
            graph_display: None,
            occurrence: 0,
        };
        let prep_err = spawn_prepare_inject(
            crate::RepaintNotifier::new(),
            local.to_path_buf(),
            merge_commit,
        )
        .rx
        .recv_timeout(Duration::from_secs(15))
        .unwrap()
        .unwrap_err();
        assert!(prep_err.contains("merge commits"), "got: {prep_err}");

        // 5. Repo with remote: pushed commits are `OnRemote`, local linear commits editable.
        let bare_dir = tempfile::tempdir().unwrap();
        run_git(bare_dir.path(), &["init", "-q", "--bare"]);
        let work_dir = tempfile::tempdir().unwrap();
        let work = work_dir.path();
        run_git(work, &["init", "-q", "-b", "main"]);
        run_git(
            work,
            &["remote", "add", "origin", bare_dir.path().to_str().unwrap()],
        );
        fs::write(work.join("f.txt"), "p1\n").unwrap();
        run_git(work, &["add", "f.txt"]);
        run_git(work, &["commit", "-q", "-m", "pushed 1"]);
        let p1 = run_git(work, &["rev-parse", "HEAD"]);
        run_git(work, &["push", "-q", "-u", "origin", "main"]);

        // When HEAD itself is pushed, nothing is editable.
        let ed_all_pushed = compute_commit_editability(work, None, DEFAULT_MAX_COMMITS, &cancel);
        assert_eq!(
            ed_all_pushed.block_reason(&p1),
            Some(CommitEditBlockReason::OnRemote)
        );

        // Adding local linear commits makes only those commits editable.
        fs::write(work.join("f.txt"), "l1\n").unwrap();
        run_git(work, &["add", "f.txt"]);
        run_git(work, &["commit", "-q", "-m", "local 1"]);
        let l1 = run_git(work, &["rev-parse", "HEAD"]);
        fs::write(work.join("f.txt"), "l2\n").unwrap();
        run_git(work, &["add", "f.txt"]);
        run_git(work, &["commit", "-q", "-m", "local 2"]);
        let l2 = run_git(work, &["rev-parse", "HEAD"]);

        let ed_remote_linear =
            compute_commit_editability(work, None, DEFAULT_MAX_COMMITS, &cancel);
        assert_eq!(ed_remote_linear.block_reason(&l2), None);
        assert_eq!(ed_remote_linear.block_reason(&l1), None);
        assert_eq!(
            ed_remote_linear.block_reason(&p1),
            Some(CommitEditBlockReason::OnRemote)
        );

        // Streaming loader emits `GitLogEvent::Editability` matching the direct calculation.
        let handle = spawn_git_log_stream(crate::RepaintNotifier::new(), work.to_path_buf(), None);
        let mut streamed_ed = None;
        while let Ok(ev) = handle.rx.recv() {
            match ev {
                GitLogEvent::Editability(ed) => streamed_ed = Some(ed),
                GitLogEvent::Done { .. } => break,
                GitLogEvent::Error(err) => panic!("unexpected stream error: {err}"),
                _ => {}
            }
        }
        assert_eq!(streamed_ed, Some(ed_remote_linear));

        // 6. Repo with remote AND a local merge distinguishes `OnRemote` vs `MergeInRebaseRange`.
        run_git(work, &["checkout", "-q", "-b", "feat", &p1]);
        fs::write(work.join("feat.txt"), "feat\n").unwrap();
        run_git(work, &["add", "feat.txt"]);
        run_git(work, &["commit", "-q", "-m", "feat commit"]);
        let feat = run_git(work, &["rev-parse", "HEAD"]);
        run_git(work, &["checkout", "-q", "main"]);
        run_git(work, &["merge", "-q", "--no-ff", "feat", "-m", "merge feat"]);
        let local_merge = run_git(work, &["rev-parse", "HEAD"]);
        fs::write(work.join("top.txt"), "top\n").unwrap();
        run_git(work, &["add", "top.txt"]);
        run_git(work, &["commit", "-q", "-m", "top commit"]);
        let top = run_git(work, &["rev-parse", "HEAD"]);

        let ed_mixed = compute_commit_editability(work, None, DEFAULT_MAX_COMMITS, &cancel);
        assert_eq!(ed_mixed.block_reason(&top), None);
        assert_eq!(
            ed_mixed.block_reason(&local_merge),
            Some(CommitEditBlockReason::MergeInRebaseRange)
        );
        assert_eq!(
            ed_mixed.block_reason(&l2),
            Some(CommitEditBlockReason::MergeInRebaseRange)
        );
        assert_eq!(
            ed_mixed.block_reason(&feat),
            Some(CommitEditBlockReason::MergeInRebaseRange)
        );
        assert_eq!(
            ed_mixed.block_reason(&p1),
            Some(CommitEditBlockReason::OnRemote)
        );

        // 7. Local-only upstream (`@{u}` pointing to a local branch with no `refs/remotes/*`).
        let track_dir = tempfile::tempdir().unwrap();
        let track = track_dir.path();
        run_git(track, &["init", "-q", "-b", "base"]);
        fs::write(track.join("b.txt"), "base\n").unwrap();
        run_git(track, &["add", "b.txt"]);
        run_git(track, &["commit", "-q", "-m", "base commit"]);
        let base_hash = run_git(track, &["rev-parse", "HEAD"]);
        run_git(track, &["checkout", "-q", "-b", "topic", "--track", "base"]);
        fs::write(track.join("b.txt"), "topic\n").unwrap();
        run_git(track, &["add", "b.txt"]);
        run_git(track, &["commit", "-q", "-m", "topic commit"]);
        let topic_hash = run_git(track, &["rev-parse", "HEAD"]);

        let ed_track = compute_commit_editability(track, None, DEFAULT_MAX_COMMITS, &cancel);
        assert_eq!(ed_track.block_reason(&topic_hash), None);
        assert_eq!(
            ed_track.block_reason(&base_hash),
            Some(CommitEditBlockReason::OnRemote)
        );

        // 8. Pushed merge commit below local linear commits: local commits above the pushed
        // merge remain editable while the pushed merge and its ancestors are `OnRemote`.
        run_git(work, &["push", "-q", "origin", "main"]);
        fs::write(work.join("after-push.txt"), "1\n").unwrap();
        run_git(work, &["add", "after-push.txt"]);
        run_git(work, &["commit", "-q", "-m", "local above pushed merge"]);
        let above_pushed_merge = run_git(work, &["rev-parse", "HEAD"]);
        let ed_above_pushed_merge =
            compute_commit_editability(work, None, DEFAULT_MAX_COMMITS, &cancel);
        assert_eq!(ed_above_pushed_merge.block_reason(&above_pushed_merge), None);
        assert_eq!(
            ed_above_pushed_merge.block_reason(&top),
            Some(CommitEditBlockReason::OnRemote)
        );
        assert_eq!(
            ed_above_pushed_merge.block_reason(&local_merge),
            Some(CommitEditBlockReason::OnRemote)
        );

        // 9. Detached HEAD protects pushed commits while allowing new detached commits.
        run_git(work, &["checkout", "-q", "--detach", "origin/main"]);
        let detached_pushed = run_git(work, &["rev-parse", "HEAD"]);
        let ed_detached_pushed =
            compute_commit_editability(work, None, DEFAULT_MAX_COMMITS, &cancel);
        assert_eq!(
            ed_detached_pushed.block_reason(&detached_pushed),
            Some(CommitEditBlockReason::OnRemote)
        );
        fs::write(work.join("detached.txt"), "d\n").unwrap();
        run_git(work, &["add", "detached.txt"]);
        run_git(work, &["commit", "-q", "-m", "detached local"]);
        let detached_local = run_git(work, &["rev-parse", "HEAD"]);
        let ed_detached_local =
            compute_commit_editability(work, None, DEFAULT_MAX_COMMITS, &cancel);
        assert_eq!(ed_detached_local.block_reason(&detached_local), None);
        assert_eq!(
            ed_detached_local.block_reason(&detached_pushed),
            Some(CommitEditBlockReason::OnRemote)
        );

        // 10. Subdir fallback when unpushed commits exceed `max_commits` and a local merge exists.
        run_git(work, &["checkout", "-q", "main"]);
        fs::create_dir_all(work.join("sub")).unwrap();
        fs::write(work.join("sub/a.txt"), "sub1\n").unwrap();
        run_git(work, &["add", "sub/a.txt"]);
        run_git(work, &["commit", "-q", "-m", "sub commit"]);
        let sub_commit = run_git(work, &["rev-parse", "HEAD"]);
        run_git(work, &["checkout", "-q", "-b", "sub-side", &top]);
        fs::write(work.join("other.txt"), "other\n").unwrap();
        run_git(work, &["add", "other.txt"]);
        run_git(work, &["commit", "-q", "-m", "side other"]);
        run_git(work, &["checkout", "-q", "main"]);
        run_git(work, &["merge", "-q", "--no-ff", "sub-side", "-m", "merge sub-side"]);
        let merge_over_sub = run_git(work, &["rev-parse", "HEAD"]);
        fs::write(work.join("other2.txt"), "other2\n").unwrap();
        run_git(work, &["add", "other2.txt"]);
        run_git(work, &["commit", "-q", "-m", "other above merge"]);
        let other_above = run_git(work, &["rev-parse", "HEAD"]);
        // With `max_commits = 2`, total unpushed commits (>2) exceed the cap, triggering the
        // `subdir` rev-list fallback so `sub_commit` is still identified as merge-blocked.
        let ed_subdir =
            compute_commit_editability(work, Some(Path::new("sub")), 2, &cancel);
        assert_eq!(ed_subdir.block_reason(&other_above), None);
        assert_eq!(
            ed_subdir.block_reason(&sub_commit),
            Some(CommitEditBlockReason::MergeInRebaseRange)
        );
        assert_eq!(
            ed_subdir.block_reason(&merge_over_sub),
            Some(CommitEditBlockReason::OnRemote)
        );
        assert_eq!(
            ed_subdir.block_reason(&top),
            Some(CommitEditBlockReason::OnRemote)
        );

        // 11. Cancellation always fails closed (`Unknown`).
        let cancelled = LfsCancelToken::new();
        cancelled.cancel();
        assert_eq!(
            compute_commit_editability(work, None, DEFAULT_MAX_COMMITS, &cancelled),
            CommitEditability::Unknown
        );
    }

    #[test]
    fn untracked_preview_handles_dash_and_output_flag_filenames_safely() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        run_git(root, &["init", "-q"]);

        let flag_name = "--output=sentinel.txt";
        fs::write(root.join(flag_name), "flag-payload\n").unwrap();
        let flag_item = DirtyFileItem {
            status_xy: "??".into(),
            path: PathBuf::from(flag_name),
            orig_path: None,
            is_untracked: true,
        };
        let flag_preview = load_dirty_file_diff_preview(root, &flag_item);
        assert!(
            !root.join("sentinel.txt").exists(),
            "untracked filename '--output=...' must not be interpreted as a git diff option"
        );
        assert!(
            flag_preview.contains("flag-payload"),
            "preview should show untracked file content, got:\n{flag_preview}"
        );

        fs::write(root.join("-"), "dash-payload\n").unwrap();
        let dash_item = DirtyFileItem {
            status_xy: "??".into(),
            path: PathBuf::from("-"),
            orig_path: None,
            is_untracked: true,
        };
        let dash_preview = load_dirty_file_diff_preview(root, &dash_item);
        assert!(
            dash_preview.contains("dash-payload"),
            "preview of '-' must read the file without blocking on stdin, got:\n{dash_preview}"
        );
    }

    #[test]
    fn commit_has_parent_and_rev_exists_distinguish_missing_from_errors() {
        let non_repo = tempfile::tempdir().unwrap();
        assert!(rev_exists(non_repo.path(), "@{u}", None).is_err());
        assert!(commit_has_parent(non_repo.path(), "HEAD", None).is_err());

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        run_git(root, &["init", "-q", "-b", "main"]);
        fs::write(root.join("a.txt"), "v1\n").unwrap();
        run_git(root, &["add", "a.txt"]);
        run_git(root, &["commit", "-q", "-m", "root"]);
        let c1 = run_git(root, &["rev-parse", "HEAD"]);

        assert_eq!(rev_exists(root, "HEAD", None), Ok(true));
        assert_eq!(rev_exists(root, "@{u}", None), Ok(false));
        assert_eq!(commit_has_parent(root, &c1, None), Ok(false));
        assert!(commit_has_parent(
            root,
            "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef",
            None
        )
        .is_err());

        fs::write(root.join("a.txt"), "v2\n").unwrap();
        run_git(root, &["add", "a.txt"]);
        run_git(root, &["commit", "-q", "-m", "second"]);
        let c2 = run_git(root, &["rev-parse", "HEAD"]);
        assert_eq!(commit_has_parent(root, &c2, None), Ok(true));
    }

    #[cfg(unix)]
    #[test]
    fn raw_byte_git_paths_handle_trailing_spaces_and_non_utf8_bytes() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let base = tempfile::tempdir().unwrap();
        let canonical_base = fs::canonicalize(base.path()).unwrap();
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let name: &[u8] = b"repo \xff trailing ";
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        let name: &[u8] = b"repo trailing ";

        let parent = canonical_base.join(OsStr::from_bytes(name));
        fs::create_dir_all(&parent).unwrap();
        run_git(&parent, &["init", "-q", "-b", "main"]);
        fs::write(parent.join("p.txt"), "parent\n").unwrap();
        run_git(&parent, &["add", "p.txt"]);
        run_git(&parent, &["commit", "-q", "-m", "parent"]);

        assert!(check_repo_ready_for_rewrite(&parent).is_ok());
        let merge_head = resolve_git_path(&parent, "MERGE_HEAD").unwrap();
        fs::write(&merge_head, "deadbeef\n").unwrap();
        assert!(check_repo_ready_for_rewrite(&parent).is_err());
        fs::remove_file(&merge_head).unwrap();

        let sub_src = canonical_base.join("sub-src");
        fs::create_dir_all(&sub_src).unwrap();
        run_git(&sub_src, &["init", "-q", "-b", "main"]);
        fs::write(sub_src.join("s.txt"), "sub\n").unwrap();
        run_git(&sub_src, &["add", "s.txt"]);
        run_git(&sub_src, &["commit", "-q", "-m", "sub"]);

        let sub_src_str = sub_src.to_str().unwrap();
        run_git(
            &parent,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "-q",
                sub_src_str,
                "child",
            ],
        );
        assert_eq!(get_parent_repo(&parent.join("child"), None), Some(parent));
    }

    #[test]
    fn post_commit_cleanup_guards_moved_head_and_reports_index_restore_failures() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        run_git(root, &["init", "-q"]);
        fs::write(root.join("a.txt"), "v1\n").unwrap();
        run_git(root, &["add", "a.txt"]);
        run_git(root, &["commit", "-q", "-m", "first"]);
        let c1 = run_git(root, &["rev-parse", "HEAD"]);
        let snap = IndexSnapshot::capture(root).unwrap();

        // When `.git/index.lock` is present, restore fails and reports the lock warning.
        let lock_path = resolve_git_path(root, "index.lock").unwrap();
        fs::write(&lock_path, b"lock").unwrap();
        let (ok, locked_note) = restore_index_snapshot(Some(&snap));
        assert!(!ok);
        assert!(locked_note.contains("index.lock"), "note: {locked_note}");
        fs::remove_file(&lock_path).unwrap();

        let (ok_none, none_note) = restore_index_snapshot(None);
        assert!(!ok_none);
        assert!(!none_note.contains("restored previous staged index"));

        // When HEAD has already moved, the pre-commit index snapshot must not be written back.
        fs::write(root.join("a.txt"), "v2\n").unwrap();
        run_git(root, &["add", "a.txt"]);
        run_git(root, &["commit", "-q", "-m", "second"]);
        let moved_note = describe_post_commit_cleanup(root, &c1, Some(&snap));
        assert!(
            moved_note.contains("HEAD already moved"),
            "note: {moved_note}"
        );
        assert!(
            run_git(root, &["diff", "--cached", "--name-only"]).is_empty(),
            "leaving index untouched prevents staging the inverse diff"
        );
    }

    #[cfg(unix)]
    #[test]
    fn streaming_command_returns_ok_when_exit_zero_races_with_cancel() {
        let cancel = Arc::new(LfsCancelToken::new());
        let cancel_on_output = Arc::clone(&cancel);
        let log = Mutex::new(String::new());
        let emit = |chunk: String| {
            // Split the token in the command string so the echoed command line emitted
            // before spawn does not trigger cancellation before the trap is installed.
            if chunk.contains("ready-for-term") {
                cancel_on_output.cancel_graceful();
            }
            log.lock().unwrap().push_str(&chunk);
        };
        let sink = MutationLogSink::new(&emit);
        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            "trap 'exit 0' TERM; printf '%s-%s-%s\\n' ready for term; sleep 5 & wait",
        ]);
        let res = run_streaming_git_command(&mut cmd, "sh-race", &sink, &cancel);
        assert!(
            res.is_ok(),
            "exit-0 completion racing with graceful cancel should return Ok"
        );
        assert!(cancel.is_cancelled());
    }

    #[test]
    fn stream_pipe_lines_retries_eintr_and_preview_strips_incomplete_ansi() {
        struct EintrReader {
            emitted_eintr: bool,
            data: &'static [u8],
        }
        impl Read for EintrReader {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if !self.emitted_eintr {
                    self.emitted_eintr = true;
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::Interrupted,
                        "simulated EINTR",
                    ));
                }
                let n = self.data.len().min(buf.len());
                buf[..n].copy_from_slice(&self.data[..n]);
                self.data = &self.data[n..];
                Ok(n)
            }
        }
        let mut out = String::new();
        stream_pipe_lines(
            EintrReader {
                emitted_eintr: false,
                data: b"after-eintr\n",
            },
            |text, _| out.push_str(&text),
        );
        assert_eq!(out, "after-eintr\n");

        assert_eq!(
            format_bounded_preview_bytes(b"ok\x1b", true),
            format!("ok{PREVIEW_TRUNCATED_SUFFIX}")
        );
        assert_eq!(
            format_bounded_preview_bytes(b"ok\x1b[", true),
            format!("ok{PREVIEW_TRUNCATED_SUFFIX}")
        );
        assert_eq!(
            format_bounded_preview_bytes(b"ok\x1b[32;1", true),
            format!("ok{PREVIEW_TRUNCATED_SUFFIX}")
        );
        assert_eq!(
            format_bounded_preview_bytes(b"ok\x1b[32m", true),
            format!("ok\x1b[32m{PREVIEW_TRUNCATED_SUFFIX}")
        );
        assert_eq!(
            truncate_preview_string("ok\x1b[32mTAIL".into(), 6),
            format!("ok{PREVIEW_TRUNCATED_SUFFIX}")
        );
    }

    #[test]
    fn create_private_temp_file_includes_random_hex_suffix_and_spawn_prepare_amend_works() {
        let tmp = create_private_temp_file("contra-test-entropy", "hello").unwrap();
        let name = tmp.file_name().unwrap().to_str().unwrap().to_owned();
        let _ = fs::remove_file(&tmp);
        let stem = name.strip_suffix(".txt").unwrap();
        let suffix = stem.rsplit('-').next().unwrap();
        assert_eq!(suffix.len(), 16, "expected 16-hex-char suffix in {name}");
        assert!(suffix.bytes().all(|b| b.is_ascii_hexdigit()));

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        run_git(root, &["init", "-q"]);
        fs::write(root.join("a.txt"), "v1\n").unwrap();
        run_git(root, &["add", "a.txt"]);
        run_git(root, &["commit", "-q", "-m", "subject line\n\nbody"]);
        let head = run_git(root, &["rev-parse", "HEAD"]);
        let commit = GitLogCommit {
            full_hash: head.clone(),
            short_hash: head[..7].to_owned(),
            date: "2026-01-01".into(),
            author_email: "dev@example.com".into(),
            branches: vec![],
            is_upstream_base: false,
            subject: "subject line".into(),
            graph_display: None,
            occurrence: 0,
        };
        let handle = spawn_prepare_amend(
            crate::RepaintNotifier::new(),
            root.to_path_buf(),
            commit,
        );
        let prepared = handle
            .rx
            .recv_timeout(Duration::from_secs(15))
            .unwrap()
            .unwrap();
        assert_eq!(prepared.message, "subject line\n\nbody\n\n");
    }

    #[test]
    fn mutation_buffer_drops_oldest_without_blocking_and_keeps_tail() {
        let (emitted_tx, emitted_rx) = mpsc::sync_channel::<()>(1);
        let handle = spawn_mutation(crate::RepaintNotifier::new(), move |emit, _| {
            let chunk = "x".repeat(64 * 1024);
            for _ in 0..48 {
                emit(chunk.clone());
            }
            emit("FINAL-DIAGNOSTIC\n".into());
            let _ = emitted_tx.send(());
            GitLogMutationOutcome::Succeeded {
                summary: "done".into(),
                has_warnings: true,
            }
        });
        // Wait until all chunks are queued before draining so the producer must
        // stay non-blocking and the undrained buffer overflows past its cap.
        emitted_rx
            .recv_timeout(Duration::from_secs(15))
            .expect("producer must not block on undrained mutation buffer");
        let started = Instant::now();
        let mut outcome = None;
        let mut saw_dropped = false;
        let mut last = String::new();
        while started.elapsed() < Duration::from_secs(15) {
            let drain = handle.drain_pending();
            saw_dropped |= drain.dropped_earlier;
            for c in drain.chunks {
                last.push_str(&c);
            }
            if let Some(o) = drain.outcome {
                outcome = Some(o);
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(matches!(
            outcome,
            Some(GitLogMutationOutcome::Succeeded {
                has_warnings: true,
                ..
            })
        ));
        assert!(saw_dropped, "undrained buffer overflow must drop oldest chunks");
        assert!(last.len() <= MUTATION_BUFFER_CAP_BYTES);
        assert!(last.ends_with("FINAL-DIAGNOSTIC\n"));
    }

    #[cfg(unix)]
    #[test]
    fn streaming_command_exit_zero_while_cancelled_preserves_warnings() {
        let cancel = Arc::new(LfsCancelToken::new());
        let cancel_on_output = Arc::clone(&cancel);
        let emit = |chunk: String| {
            if chunk.contains("ready-for-warn") {
                cancel_on_output.cancel_graceful();
            }
        };
        let sink = MutationLogSink::new(&emit);
        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            "trap 'printf \"CONFLICT (content): Merge conflict in a.txt\\n\"; exit 0' TERM; printf '%s-%s-%s\\n' ready for warn; sleep 5 & wait",
        ]);
        let res = run_streaming_git_command(&mut cmd, "sh-warn-race", &sink, &cancel);
        assert!(res.is_ok(), "exit 0 should succeed even when cancelled");
        assert!(cancel.is_cancelled());
        assert!(
            sink.has_warnings(),
            "trailing warning emitted on exit-0 cancel race must be recorded"
        );
    }

    #[test]
    fn parse_git_log_graph_line_handles_commits_connectors_and_special_subjects() {
        let bases = HashSet::new();
        let full = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let other_full = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let local_refs = HashMap::from([(
            full.to_owned(),
            vec![
                "main".to_owned(),
                "feat/sub".to_owned(),
                "tag:foo".to_owned(),
                "origin/main".to_owned(),
            ],
        )]);

        // Pure graph connector line (no `\x00`).
        let conn = parse_git_log_graph_line(
            b"\x1b[31m|\x1b[m\x1b[32m\\\x1b[m  \r\n",
            &bases,
            Some(&local_refs),
        );
        assert_eq!(
            conn,
            Some(GitLogGraphLine::Connector(
                "\x1b[31m|\x1b[m\x1b[32m\\\x1b[m  ".into()
            ))
        );

        // Blank line is ignored.
        assert_eq!(
            parse_git_log_graph_line(b"\r\n", &bases, Some(&local_refs)),
            None
        );

        // Commit line whose author email and subject contain `\x1f` and ANSI escapes,
        // mixing local (with `/`, `tag:` prefix, and `origin/main` collision), remote,
        // tag matching branch name, `grafted`, and stash decorations.
        let raw = format!(
            "\x1b[31m|\x1b[m * \x00{full}\x00aaaaaaa\x002026-12-27 10:00:00\x00dev\x1f\x1b[31m@example.com\x00 \x1b[32m(main)\x1b[m\x00HEAD -> main, feat/sub, tag:foo, tag: main, upstream/main, origin/HEAD, grafted, ORIG_HEAD, refs/stash\x00keep\x1fsubject\n"
        );
        let parsed =
            parse_git_log_graph_line(raw.as_bytes(), &bases, Some(&local_refs)).unwrap();
        let GitLogGraphLine::Commit(commit) = parsed else {
            panic!("expected Commit, got {parsed:?}");
        };
        assert_eq!(commit.full_hash, full);
        assert_eq!(commit.short_hash, "aaaaaaa");
        assert_eq!(commit.date, "2026-12-27 10:00:00");
        assert_eq!(commit.author_email, "dev\x1f\x1b[31m@example.com");
        assert_eq!(commit.subject, "keep\x1fsubject");
        assert_eq!(
            commit.copyable_branch_names(),
            vec!["main", "feat/sub", "tag:foo"]
        );
        assert!(commit
            .branches
            .iter()
            .any(|b| b.name == "upstream/main" && b.is_remote()));
        let graph = commit.graph_display.expect("graph_display should be populated");
        assert_eq!(graph.graph_prefix, "\x1b[31m|\x1b[m * ");
        assert_eq!(graph.styled_decorations, " \x1b[32m(main)\x1b[m");

        // On a different commit SHA, `origin/main` is classified as remote (not
        // shadowed by local `refs/heads/origin/main` on `full`), `grafted` and
        // `ORIG_HEAD` are excluded, and `origin/HEAD -> origin/main` drops `origin/HEAD`.
        let remote_raw = format!(
            "* \x00{other_full}\x00bbbbbbb\x002026-12-27 10:00:00\x00dev@example.com\x00\x00HEAD, grafted, ORIG_HEAD, origin/HEAD -> origin/main, upstream/main, refs/stash\x00subj\n"
        );
        let GitLogGraphLine::Commit(remote_commit) =
            parse_git_log_graph_line(remote_raw.as_bytes(), &bases, Some(&local_refs)).unwrap()
        else {
            panic!("expected Commit");
        };
        assert_eq!(
            remote_commit.copyable_branch_names(),
            vec!["origin/main", "upstream/main"]
        );

        // Shallow-clone root decorated only with `grafted` exposes no copyable branch,
        // including in full-decoration mode.
        let grafted_raw = b"cccc3333\x1fcccc333\x1f2026-12-27 10:00:00\x1fdev@example.com\x1fgrafted, refs/remotes/origin/main\x1fshallow\0";
        let grafted_commits = parse_git_log_output(grafted_raw, &bases);
        assert_eq!(
            grafted_commits[0].copyable_branch_names(),
            vec!["origin/main"]
        );

        // Short decorations must not double-strip `refs/heads/` or `refs/remotes/`
        // from branches whose short names literally begin with those prefixes.
        let nested_refs = HashMap::from([(
            full.to_owned(),
            vec![
                "refs/heads/nested".to_owned(),
                "refs/remotes/origin/fake".to_owned(),
            ],
        )]);
        let nested_raw = format!(
            "* \x00{full}\x00aaaaaaa\x002026-12-27 10:00:00\x00dev@example.com\x00\x00refs/heads/nested, refs/remotes/origin/fake\x00subj\n"
        );
        let GitLogGraphLine::Commit(nested_commit) =
            parse_git_log_graph_line(nested_raw.as_bytes(), &bases, Some(&nested_refs)).unwrap()
        else {
            panic!("expected Commit");
        };
        assert_eq!(
            nested_commit.copyable_branch_names(),
            vec!["refs/heads/nested", "refs/remotes/origin/fake"]
        );

        // When `local_refs` is unavailable (`None`), pseudorefs and `origin/HEAD`
        // are excluded, unslashed refs stay `Local`, and slashed refs stay `Remote`.
        let fallback_raw = format!(
            "* \x00{full}\x00aaaaaaa\x002026-12-27 10:00:00\x00dev@example.com\x00\x00HEAD, grafted, replaced, ORIG_HEAD, FETCH_HEAD, REBASE_HEAD, origin/HEAD -> origin/main, main\x00subj\n"
        );
        let GitLogGraphLine::Commit(fallback_commit) =
            parse_git_log_graph_line(fallback_raw.as_bytes(), &bases, None).unwrap()
        else {
            panic!("expected Commit");
        };
        assert_eq!(fallback_commit.copyable_branch_names(), vec!["main"]);

        let fallback_remote_raw = format!(
            "* \x00{full}\x00aaaaaaa\x002026-12-27 10:00:00\x00dev@example.com\x00\x00grafted, ORIG_HEAD, origin/HEAD, origin/main\x00subj\n"
        );
        let GitLogGraphLine::Commit(fallback_remote_commit) =
            parse_git_log_graph_line(fallback_remote_raw.as_bytes(), &bases, None).unwrap()
        else {
            panic!("expected Commit");
        };
        assert_eq!(
            fallback_remote_commit.copyable_branch_names(),
            vec!["origin/main"]
        );

        // Commit with empty decorations and empty subject still parses cleanly.
        let empty_subj = format!(
            "* \x00{full}\x00aaaaaaa\x002026-12-27 10:00:00\x00dev@example.com\x00\x00\x00\n"
        );
        let parsed_empty =
            parse_git_log_graph_line(empty_subj.as_bytes(), &bases, Some(&local_refs)).unwrap();
        assert!(matches!(
            parsed_empty,
            GitLogGraphLine::Commit(c)
                if c.subject.is_empty()
                    && c.full_hash == full
                    && c.branches.is_empty()
                    && c.graph_display
                        .as_deref()
                        .is_some_and(|g| g.styled_decorations.is_empty())
        ));
    }

    #[test]
    fn spawn_git_log_stream_graph_mode_walks_all_local_branches_and_excludes_remote_only() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        run_git(root, &["init", "-q", "-b", "main"]);
        fs::write(root.join("a.txt"), "1\n").unwrap();
        run_git(root, &["add", "a.txt"]);
        run_git(root, &["commit", "-q", "-m", "initial"]);
        let initial = run_git(root, &["rev-parse", "HEAD"]);

        // Create a remote-only orphan commit that is NOT reachable from any local branch.
        run_git(root, &["checkout", "-q", "--orphan", "tmp_remote"]);
        fs::write(root.join("remote.txt"), "r\n").unwrap();
        run_git(root, &["add", "remote.txt"]);
        run_git(root, &["commit", "-q", "-m", "remote only commit"]);
        let remote_only = run_git(root, &["rev-parse", "HEAD"]);
        run_git(
            root,
            &["update-ref", "refs/remotes/origin/remote_only", &remote_only],
        );
        run_git(root, &["checkout", "-q", "main"]);
        run_git(root, &["branch", "-D", "tmp_remote"]);

        // Create a merged feature branch and an unmerged side local branch.
        run_git(root, &["checkout", "-q", "-b", "feat"]);
        fs::write(root.join("b.txt"), "2\n").unwrap();
        run_git(root, &["add", "b.txt"]);
        run_git(root, &["commit", "-q", "-m", "feat commit"]);
        let feat = run_git(root, &["rev-parse", "HEAD"]);

        run_git(root, &["checkout", "-q", "main"]);
        fs::write(root.join("c.txt"), "3\n").unwrap();
        run_git(root, &["add", "c.txt"]);
        run_git(root, &["commit", "-q", "-m", "main commit"]);
        let main_c = run_git(root, &["rev-parse", "HEAD"]);
        run_git(root, &["merge", "-q", "--no-ff", "feat", "-m", "merge feat"]);
        let merge_c = run_git(root, &["rev-parse", "HEAD"]);

        run_git(root, &["checkout", "-q", "-b", "side", &initial]);
        fs::write(root.join("s.txt"), "s\n").unwrap();
        run_git(root, &["add", "s.txt"]);
        run_git(root, &["commit", "-q", "-m", "side branch commit"]);
        let side = run_git(root, &["rev-parse", "HEAD"]);
        run_git(root, &["checkout", "-q", "main"]);

        let handle = spawn_git_log_stream_with_mode(
            crate::RepaintNotifier::new(),
            root.to_path_buf(),
            None,
            GitLogMode::Graph,
        );
        let mut commits = Vec::new();
        let mut connectors = Vec::new();
        let mut editability = None;
        loop {
            match handle.rx.recv_timeout(Duration::from_secs(15)).unwrap() {
                GitLogEvent::GraphBatch(batch) => {
                    for line in batch {
                        match line {
                            GitLogGraphLine::Commit(c) => commits.push(c),
                            GitLogGraphLine::Connector(s) => connectors.push(s),
                        }
                    }
                }
                GitLogEvent::Editability(ed) => editability = Some(ed),
                GitLogEvent::Done { .. } => break,
                GitLogEvent::Error(err) => panic!("unexpected graph stream error: {err}"),
                _ => {}
            }
        }

        let hashes: HashSet<&str> = commits.iter().map(|c| c.full_hash.as_str()).collect();
        assert!(hashes.contains(initial.as_str()));
        assert!(hashes.contains(feat.as_str()));
        assert!(hashes.contains(main_c.as_str()));
        assert!(hashes.contains(merge_c.as_str()));
        assert!(hashes.contains(side.as_str()), "unmerged local branch must appear");
        assert!(
            !hashes.contains(remote_only.as_str()),
            "remote-only branch commit must not be walked"
        );
        assert!(
            !connectors.is_empty(),
            "merge + side branch history should produce graph connector lines"
        );
        for c in &commits {
            let graph = c.graph_display.as_ref().expect("graph_display missing");
            assert!(
                !graph.graph_prefix.is_empty(),
                "expected graph prefix for commit {}",
                c.short_hash
            );
            assert!(!c.author_email.is_empty());
            assert!(!c.date.is_empty());
        }
        let merge_entry = commits
            .iter()
            .find(|c| c.full_hash == merge_c)
            .expect("merge commit present");
        assert!(
            merge_entry
                .graph_display
                .as_ref()
                .unwrap()
                .styled_decorations
                .contains("main"),
            "expected main ref decoration on merge commit"
        );

        // Editability in Graph mode: HEAD merge is editable, HEAD ancestors below merge are
        // merge-blocked, and the unmerged `side` commit is blocked as `NotOnHead`.
        let ed = editability.expect("Editability event should be emitted");
        assert_eq!(ed.block_reason(&merge_c), None);
        assert_eq!(
            ed.block_reason(&main_c),
            Some(CommitEditBlockReason::MergeInRebaseRange)
        );
        assert_eq!(
            ed.block_reason(&side),
            Some(CommitEditBlockReason::NotOnHead)
        );
    }

    #[test]
    fn compute_commit_editability_graph_mode_marks_other_local_branch_not_on_head() {
        let cancel = LfsCancelToken::new();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        run_git(root, &["init", "-q", "-b", "main"]);
        fs::write(root.join("a.txt"), "1\n").unwrap();
        run_git(root, &["add", "a.txt"]);
        run_git(root, &["commit", "-q", "-m", "base"]);
        let base = run_git(root, &["rev-parse", "HEAD"]);

        run_git(root, &["checkout", "-q", "-b", "other"]);
        fs::write(root.join("o.txt"), "2\n").unwrap();
        run_git(root, &["add", "o.txt"]);
        run_git(root, &["commit", "-q", "-m", "other commit"]);
        let other = run_git(root, &["rev-parse", "HEAD"]);

        run_git(root, &["checkout", "-q", "main"]);
        fs::write(root.join("m.txt"), "3\n").unwrap();
        run_git(root, &["add", "m.txt"]);
        run_git(root, &["commit", "-q", "-m", "main commit"]);
        let main_head = run_git(root, &["rev-parse", "HEAD"]);

        // Local-only repo without merges: HEAD commits editable, other local branch `NotOnHead`.
        let ed = compute_commit_editability_for_mode(
            root,
            None,
            DEFAULT_MAX_COMMITS,
            GitLogMode::Graph,
            &cancel,
        );
        assert_eq!(ed.block_reason(&main_head), None);
        assert_eq!(ed.block_reason(&base), None);
        assert_eq!(ed.block_reason(&other), Some(CommitEditBlockReason::NotOnHead));

        // Even when `max_commits` is smaller than HEAD's commit count, `NotOnHead` stays accurate.
        let ed_small_cap =
            compute_commit_editability_for_mode(root, None, 1, GitLogMode::Graph, &cancel);
        assert_eq!(ed_small_cap.block_reason(&main_head), None);
        assert_eq!(ed_small_cap.block_reason(&base), None);
        assert_eq!(
            ed_small_cap.block_reason(&other),
            Some(CommitEditBlockReason::NotOnHead)
        );
    }

    #[test]
    fn graph_mode_handles_remote_editability_under_small_cap_detached_head_head_file_and_subdir() {
        let cancel = LfsCancelToken::new();
        let bare_dir = tempfile::tempdir().unwrap();
        run_git(bare_dir.path(), &["init", "-q", "--bare"]);

        let work_dir = tempfile::tempdir().unwrap();
        let root = work_dir.path();
        run_git(root, &["init", "-q", "-b", "main"]);
        run_git(
            root,
            &["remote", "add", "origin", bare_dir.path().to_str().unwrap()],
        );

        // Create a file literally named `HEAD` in the repo root to verify `--` disambiguation.
        fs::write(root.join("HEAD"), "not a git ref\n").unwrap();
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join("sub/file.txt"), "v1\n").unwrap();
        run_git(root, &["add", "HEAD", "sub/file.txt"]);
        run_git(root, &["commit", "-q", "-m", "pushed base"]);
        let pushed_1 = run_git(root, &["rev-parse", "HEAD"]);

        fs::write(root.join("root.txt"), "r1\n").unwrap();
        run_git(root, &["add", "root.txt"]);
        run_git(root, &["commit", "-q", "-m", "pushed 2"]);
        let pushed_2 = run_git(root, &["rev-parse", "HEAD"]);
        run_git(root, &["push", "-q", "-u", "origin", "main"]);

        // Create an unpushed commit on another local branch.
        run_git(root, &["checkout", "-q", "-b", "topic", &pushed_2]);
        fs::write(root.join("sub/file.txt"), "topic\n").unwrap();
        run_git(root, &["add", "sub/file.txt"]);
        run_git(root, &["commit", "-q", "-m", "topic sub change"]);
        let topic_commit = run_git(root, &["rev-parse", "HEAD"]);

        // Add a local commit on `main`.
        run_git(root, &["checkout", "-q", "main"]);
        fs::write(root.join("root.txt"), "r2\n").unwrap();
        run_git(root, &["add", "root.txt"]);
        run_git(root, &["commit", "-q", "-m", "local main"]);
        let local_main = run_git(root, &["rev-parse", "HEAD"]);

        // Remote-aware editability with `max_commits = 1` (< HEAD's 3 commits) still
        // distinguishes local editable HEAD, pushed OnRemote, and other-branch NotOnHead.
        let ed = compute_commit_editability_for_mode(root, None, 1, GitLogMode::Graph, &cancel);
        assert_eq!(ed.block_reason(&local_main), None);
        assert_eq!(
            ed.block_reason(&pushed_1),
            Some(CommitEditBlockReason::OnRemote)
        );
        assert_eq!(
            ed.block_reason(&topic_commit),
            Some(CommitEditBlockReason::NotOnHead)
        );

        // Graph streaming with a literal `HEAD` file in root succeeds (no ambiguous argument error).
        let collect_hashes = |subdir: Option<PathBuf>| -> HashSet<String> {
            let handle = spawn_git_log_stream_with_mode(
                crate::RepaintNotifier::new(),
                root.to_path_buf(),
                subdir,
                GitLogMode::Graph,
            );
            let mut hashes = HashSet::new();
            loop {
                match handle.rx.recv_timeout(Duration::from_secs(15)).unwrap() {
                    GitLogEvent::GraphBatch(batch) => {
                        for line in batch {
                            if let GitLogGraphLine::Commit(c) = line {
                                hashes.insert(c.full_hash);
                            }
                        }
                    }
                    GitLogEvent::Done { .. } => break,
                    GitLogEvent::Error(err) => panic!("graph stream failed: {err}"),
                    _ => {}
                }
            }
            hashes
        };

        let all_hashes = collect_hashes(None);
        assert!(all_hashes.contains(&local_main));
        assert!(all_hashes.contains(&topic_commit));

        // Subdir-scoped graph streaming filters to commits touching `sub/` across local branches.
        let sub_hashes = collect_hashes(Some(PathBuf::from("sub")));
        assert!(sub_hashes.contains(&pushed_1));
        assert!(sub_hashes.contains(&topic_commit));
        assert!(!sub_hashes.contains(&local_main));

        // Detached HEAD ahead of `main` is also streamed and marks `main`/`topic` as `NotOnHead`.
        run_git(root, &["checkout", "-q", "--detach", &pushed_2]);
        fs::write(root.join("detached.txt"), "d\n").unwrap();
        run_git(root, &["add", "detached.txt"]);
        run_git(root, &["commit", "-q", "-m", "detached commit"]);
        let detached_hash = run_git(root, &["rev-parse", "HEAD"]);

        let detached_hashes = collect_hashes(None);
        assert!(detached_hashes.contains(&detached_hash));
        assert!(detached_hashes.contains(&local_main));
        assert!(detached_hashes.contains(&topic_commit));

        let ed_detached = compute_commit_editability_for_mode(
            root,
            None,
            DEFAULT_MAX_COMMITS,
            GitLogMode::Graph,
            &cancel,
        );
        assert_eq!(ed_detached.block_reason(&detached_hash), None);
        assert_eq!(
            ed_detached.block_reason(&local_main),
            Some(CommitEditBlockReason::NotOnHead)
        );
        assert_eq!(
            ed_detached.block_reason(&topic_commit),
            Some(CommitEditBlockReason::NotOnHead)
        );

        // Unborn orphan HEAD still streams other local branches in Graph mode with NotOnHead editability.
        run_git(root, &["checkout", "-q", "--orphan", "unborn_orphan"]);
        run_git(root, &["rm", "-rf", "-q", "."]);
        let handle = spawn_git_log_stream_with_mode(
            crate::RepaintNotifier::new(),
            root.to_path_buf(),
            None,
            GitLogMode::Graph,
        );
        let mut orphan_hashes = HashSet::new();
        let mut orphan_ed = None;
        loop {
            match handle.rx.recv_timeout(Duration::from_secs(15)).unwrap() {
                GitLogEvent::GraphBatch(batch) => {
                    for line in batch {
                        if let GitLogGraphLine::Commit(c) = line {
                            orphan_hashes.insert(c.full_hash);
                        }
                    }
                }
                GitLogEvent::Editability(ed) => orphan_ed = Some(ed),
                GitLogEvent::Done { .. } => break,
                GitLogEvent::Error(err) => panic!("orphan graph stream failed: {err}"),
                _ => {}
            }
        }
        assert!(orphan_hashes.contains(&local_main));
        assert!(orphan_hashes.contains(&topic_commit));
        assert_eq!(
            orphan_ed.expect("editability emitted on unborn orphan").block_reason(&local_main),
            Some(CommitEditBlockReason::NotOnHead)
        );

        // Non-UTF-8 `i18n.logOutputEncoding` is overridden by `--encoding=UTF-8`.
        run_git(root, &["checkout", "-q", "main"]);
        run_git(root, &["config", "i18n.logOutputEncoding", "ISO-8859-1"]);
        fs::write(root.join("utf8.txt"), "u\n").unwrap();
        run_git(root, &["add", "utf8.txt"]);
        run_git(root, &["commit", "-q", "-m", "café 日本語"]);
        let utf8_commits = load_commits(root, None, &HashSet::new(), 5).unwrap();
        assert_eq!(utf8_commits[0].subject, "café 日本語");
    }

    fn run_git_at(dir: &Path, args: &[&str], unix_ts: &str) -> String {
        let out = Command::new("git")
            .env("LC_ALL", "C")
            .env("GIT_AUTHOR_NAME", "Test User")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test User")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .env("GIT_AUTHOR_DATE", unix_ts)
            .env("GIT_COMMITTER_DATE", unix_ts)
            .current_dir(dir)
            .args(args)
            .output()
            .expect("git should spawn");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn collect_local_branches_stream(
        root: &Path,
        subdir: Option<&Path>,
    ) -> (Vec<GitLogLocalBranchesItem>, Option<CommitEditability>) {
        let handle = spawn_git_log_stream_with_mode(
            crate::RepaintNotifier::new(),
            root.to_path_buf(),
            subdir.map(Path::to_path_buf),
            GitLogMode::LocalBranches,
        );
        let mut final_items = None;
        let mut saw_final = false;
        let mut editability = None;
        loop {
            match handle.rx.recv_timeout(Duration::from_secs(15)).unwrap() {
                GitLogEvent::LocalBranchesReplace { items, is_final } => {
                    assert!(
                        !(saw_final && !is_final),
                        "non-final preview must never arrive after final replacement"
                    );
                    if is_final {
                        saw_final = true;
                        final_items = Some(items);
                    }
                }
                GitLogEvent::Editability(ed) => editability = Some(ed),
                GitLogEvent::Done { .. } => break,
                GitLogEvent::Error(err) => panic!("local branches stream failed: {err}"),
                _ => {}
            }
        }
        (
            final_items.expect("final LocalBranchesReplace should be emitted"),
            editability,
        )
    }

    #[test]
    fn local_branches_groups_newest_first_with_head_first_boundaries_and_occurrences() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        run_git_at(root, &["init", "-q", "-b", "main"], "1700000000 +0000");
        fs::write(root.join("f.txt"), "r1\n").unwrap();
        run_git_at(root, &["add", "."], "1700000001 +0000");
        run_git_at(root, &["commit", "-q", "-m", "r1"], "1700000001 +0000");
        let r1 = run_git(root, &["rev-parse", "HEAD"]);

        fs::write(root.join("f.txt"), "r2\n").unwrap();
        run_git_at(root, &["add", "."], "1700000010 +0000");
        run_git_at(root, &["commit", "-q", "-m", "r2"], "1700000010 +0000");
        let r2 = run_git(root, &["rev-parse", "HEAD"]);
        run_git(root, &["update-ref", "refs/remotes/origin/main", &r2]);

        // Clean branch pointing directly at origin/main should be omitted.
        run_git(root, &["branch", "clean", &r2]);

        // Two branches sharing older boundary r1.
        run_git(root, &["checkout", "-q", "-b", "old-a", &r1]);
        fs::write(root.join("a.txt"), "a1\n").unwrap();
        run_git_at(root, &["add", "."], "1700000020 +0000");
        run_git_at(root, &["commit", "-q", "-m", "a1"], "1700000020 +0000");
        let a1 = run_git(root, &["rev-parse", "HEAD"]);

        run_git(root, &["checkout", "-q", "-b", "old-b", &r1]);
        fs::write(root.join("b.txt"), "b1\n").unwrap();
        run_git_at(root, &["add", "."], "1700000040 +0000");
        run_git_at(root, &["commit", "-q", "-m", "b1"], "1700000040 +0000");
        let b1 = run_git(root, &["rev-parse", "HEAD"]);

        // Stacked branches on r2: stack-base is already contained in stack-top.
        run_git(root, &["checkout", "-q", "-b", "stack-base", &r2]);
        fs::write(root.join("s.txt"), "s1\n").unwrap();
        run_git_at(root, &["add", "."], "1700000050 +0000");
        run_git_at(root, &["commit", "-q", "-m", "s1"], "1700000050 +0000");
        let s1 = run_git(root, &["rev-parse", "HEAD"]);

        run_git(root, &["checkout", "-q", "-b", "stack-top", &s1]);
        fs::write(root.join("s.txt"), "s2\n").unwrap();
        run_git_at(root, &["add", "."], "1700000060 +0000");
        run_git_at(root, &["commit", "-q", "-m", "s2"], "1700000060 +0000");
        let s2 = run_git(root, &["rev-parse", "HEAD"]);

        // HEAD branch with an older timestamp than stack-top still renders first.
        run_git(root, &["checkout", "-q", "main"]);
        fs::write(root.join("h.txt"), "h1\n").unwrap();
        run_git_at(root, &["add", "."], "1700000030 +0000");
        run_git_at(root, &["commit", "-q", "-m", "h1"], "1700000030 +0000");
        let h1 = run_git(root, &["rev-parse", "HEAD"]);

        fs::write(root.join("h.txt"), "h2\n").unwrap();
        run_git_at(root, &["add", "."], "1700000031 +0000");
        run_git_at(root, &["commit", "-q", "-m", "h2"], "1700000031 +0000");
        let h2 = run_git(root, &["rev-parse", "HEAD"]);

        let (items, editability) = collect_local_branches_stream(root, None);
        let summary: Vec<String> = items
            .iter()
            .map(|item| match item {
                GitLogLocalBranchesItem::Separator => "---".to_owned(),
                GitLogLocalBranchesItem::Commit(c) => {
                    format!("{}#{}:{}", c.full_hash, c.occurrence, c.is_upstream_base)
                }
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                format!("{h2}#0:false"),
                format!("{h1}#0:false"),
                format!("{r2}#0:true"),
                "---".to_owned(),
                format!("{s2}#0:false"),
                format!("{s1}#0:false"),
                format!("{r2}#1:true"),
                "---".to_owned(),
                format!("{b1}#0:false"),
                format!("{r1}#0:true"),
                "---".to_owned(),
                format!("{a1}#0:false"),
                format!("{r1}#1:true"),
            ]
        );

        let keys: HashSet<String> = items
            .iter()
            .enumerate()
            .map(|(idx, item)| match item {
                GitLogLocalBranchesItem::Commit(c) => GitLogRow::Commit(Box::new(c.clone())).stable_key(),
                GitLogLocalBranchesItem::Separator => GitLogRow::Separator { line_index: idx }.stable_key(),
            })
            .collect();
        assert_eq!(keys.len(), items.len(), "every row must have a unique stable_key");
        assert!(keys.contains(&format!("commit:{r2}")));
        assert!(keys.contains(&format!("commit:{r2}#1")));

        let ed = editability.expect("editability should be emitted");
        assert_eq!(ed.block_reason(&h2), None);
        assert_eq!(ed.block_reason(&h1), None);
        assert_eq!(ed.block_reason(&r2), Some(CommitEditBlockReason::OnRemote));
        assert_eq!(ed.block_reason(&r1), Some(CommitEditBlockReason::OnRemote));
        assert_eq!(ed.block_reason(&s2), Some(CommitEditBlockReason::NotOnHead));
        assert_eq!(ed.block_reason(&b1), Some(CommitEditBlockReason::NotOnHead));
        assert_eq!(ed.block_reason(&a1), Some(CommitEditBlockReason::NotOnHead));
    }

    #[test]
    fn local_branches_handles_detached_head_orphan_no_remotes_and_subdir_tip() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        run_git_at(root, &["init", "-q", "-b", "main"], "1700000000 +0000");
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join("sub/a.txt"), "base\n").unwrap();
        run_git_at(root, &["add", "."], "1700000001 +0000");
        run_git_at(root, &["commit", "-q", "-m", "base"], "1700000001 +0000");
        let base = run_git(root, &["rev-parse", "HEAD"]);

        // Without remotes, local commits are returned without upstream-base markers.
        let (no_remote_items, _) = collect_local_branches_stream(root, None);
        assert_eq!(no_remote_items.len(), 1);
        match &no_remote_items[0] {
            GitLogLocalBranchesItem::Commit(c) => {
                assert_eq!(c.full_hash, base);
                assert!(!c.is_upstream_base);
            }
            _ => panic!("expected commit"),
        }

        // With `base` on remote, a clean repo yields zero items.
        run_git(root, &["update-ref", "refs/remotes/origin/main", &base]);
        let (clean_items, _) = collect_local_branches_stream(root, None);
        assert!(clean_items.is_empty());

        // Branch whose tip does not touch `sub/`, while its parent does.
        run_git(root, &["checkout", "-q", "-b", "feat"]);
        fs::write(root.join("sub/a.txt"), "feat-sub\n").unwrap();
        run_git_at(root, &["add", "."], "1700000010 +0000");
        run_git_at(root, &["commit", "-q", "-m", "feat-sub"], "1700000010 +0000");
        let feat_sub = run_git(root, &["rev-parse", "HEAD"]);
        fs::write(root.join("root.txt"), "tip-outside-sub\n").unwrap();
        run_git_at(root, &["add", "."], "1700000020 +0000");
        run_git_at(root, &["commit", "-q", "-m", "feat-tip"], "1700000020 +0000");

        // Detached HEAD commit should render first even with a newer timestamp.
        run_git(root, &["checkout", "-q", "--detach", &base]);
        fs::write(root.join("sub/d.txt"), "det\n").unwrap();
        run_git_at(root, &["add", "."], "1700000030 +0000");
        run_git_at(root, &["commit", "-q", "-m", "detached"], "1700000030 +0000");
        let detached = run_git(root, &["rev-parse", "HEAD"]);
        // A branch sharing detached HEAD's exact SHA must not duplicate the group.
        run_git(root, &["branch", "same-as-detached", &detached]);

        let (sub_items, _) = collect_local_branches_stream(root, Some(Path::new("sub")));
        let hashes: Vec<&str> = sub_items
            .iter()
            .map(|item| match item {
                GitLogLocalBranchesItem::Separator => "---",
                GitLogLocalBranchesItem::Commit(c) => c.full_hash.as_str(),
            })
            .collect();
        assert_eq!(
            hashes,
            vec![detached.as_str(), base.as_str(), "---", feat_sub.as_str(), base.as_str()]
        );

        // Unborn orphan HEAD still shows unpushed commits on other branches as NotOnHead.
        run_git(root, &["checkout", "-q", "--orphan", "empty-orphan"]);
        run_git(root, &["rm", "-rf", "-q", "."]);
        let (orphan_items, orphan_ed) = collect_local_branches_stream(root, None);
        assert!(orphan_items
            .iter()
            .any(|i| matches!(i, GitLogLocalBranchesItem::Commit(c) if c.full_hash == feat_sub)));
        assert_eq!(
            orphan_ed.unwrap().block_reason(&feat_sub),
            Some(CommitEditBlockReason::NotOnHead)
        );
    }

    #[test]
    fn local_branches_cap_does_not_mark_cutoff_as_upstream_base() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        run_git_at(root, &["init", "-q", "-b", "main"], "1700000000 +0000");
        for i in 0..4 {
            fs::write(root.join("f.txt"), format!("{i}\n")).unwrap();
            let ts = format!("{} +0000", 1700000001 + i * 10);
            run_git_at(root, &["add", "."], &ts);
            run_git_at(root, &["commit", "-q", "-m", &format!("c{i}")], &ts);
        }
        let cancel = LfsCancelToken::new();
        let nodes = collect_local_branch_records(root, None, 2, false, true, &cancel)
            .unwrap()
            .unwrap();
        let preview = build_local_branches_head_preview(&nodes, 2);
        assert!(
            preview
                .iter()
                .all(|i| !matches!(i, GitLogLocalBranchesItem::Commit(c) if c.is_upstream_base)),
            "hitting the -n safety cap must not label the cutoff commit as upstream-base"
        );
    }

    #[test]
    fn cancel_child_token_cancels_independently_and_with_parent() {
        let parent = LfsCancelToken::new();
        let child_a = parent.child_token();
        let child_b = parent.child_token();

        child_a.cancel();
        assert!(child_a.is_cancelled());
        assert!(!parent.is_cancelled());
        assert!(!child_b.is_cancelled());

        parent.cancel();
        assert!(child_b.is_cancelled());
        assert!(
            parent.child_token().is_cancelled(),
            "child tokens created after parent cancellation start cancelled"
        );
    }

    #[test]
    fn local_branches_bounds_repeated_shared_ancestors_across_forked_branches() {
        let make_node = |id: &str, parent: Option<&str>| ParsedLocalBranchCommit {
            is_boundary: false,
            source: "main".to_owned(),
            parents: parent.into_iter().map(str::to_owned).collect(),
            commit: GitLogCommit {
                full_hash: id.to_owned(),
                short_hash: id.to_owned(),
                date: "2026-12-28 10:00:00".to_owned(),
                author_email: "dev@example.com".to_owned(),
                branches: Vec::new(),
                is_upstream_base: false,
                subject: id.to_owned(),
                graph_display: None,
                occurrence: 0,
            },
        };
        // 15 forked tips all sharing a 20-commit unpushed ancestor chain.
        let mut nodes = Vec::new();
        let mut tips = Vec::new();
        for i in 0..15 {
            let id = format!("f{i:02}");
            nodes.push(make_node(&id, Some("s00")));
            tips.push(LocalBranchTip {
                sha: id.clone(),
                short_name: format!("branch-{i}"),
                is_head: i == 0,
            });
        }
        for i in 0..20 {
            let id = format!("s{i:02}");
            let parent = (i + 1 < 20).then(|| format!("s{:02}", i + 1));
            nodes.push(make_node(&id, parent.as_deref()));
        }

        let max_commits = 25;
        let items = group_local_branch_commits(&tips, &nodes, max_commits, false);
        let commit_hashes: Vec<&str> = items
            .iter()
            .filter_map(|item| match item {
                GitLogLocalBranchesItem::Commit(c) => Some(c.full_hash.as_str()),
                GitLogLocalBranchesItem::Separator => None,
            })
            .collect();
        assert!(
            commit_hashes.len() <= max_commits * 2,
            "expected bounded output <= {}, got {}",
            max_commits * 2,
            commit_hashes.len()
        );
        for i in 0..15 {
            let id = format!("f{i:02}");
            assert!(
                commit_hashes.contains(&id.as_str()),
                "forked tip {id} must still be shown"
            );
        }
    }

    #[test]
    fn local_branches_preview_skip_and_derived_editability_cover_merge_clean_diverged_and_local_upstream() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let cancel = LfsCancelToken::new();
        run_git_at(root, &["init", "-q", "-b", "main"], "1700000000 +0000");
        fs::write(root.join("f.txt"), "base\n").unwrap();
        run_git_at(root, &["add", "."], "1700000001 +0000");
        run_git_at(root, &["commit", "-q", "-m", "base"], "1700000001 +0000");
        let base = run_git(root, &["rev-parse", "HEAD"]);
        run_git(root, &["update-ref", "refs/remotes/origin/main", &base]);
        run_git(root, &["config", "remote.origin.fetch", "+refs/heads/*:refs/remotes/origin/*"]);
        run_git(root, &["config", "branch.main.remote", "origin"]);
        run_git(root, &["config", "branch.main.merge", "refs/heads/main"]);

        // Single local branch (`main`) skips the redundant HEAD preview walk.
        assert!(!should_spawn_head_preview(root, &cancel));
        assert!(inspect_local_branches_remote_scope(root, &cancel)
            .unwrap()
            .covered_by_remotes());

        // Diverged remote commit + branch built on it.
        run_git(root, &["checkout", "-q", "--orphan", "div-remote"]);
        run_git(root, &["rm", "-rf", "-q", "."]);
        fs::write(root.join("d.txt"), "dr\n").unwrap();
        run_git_at(root, &["add", "."], "1700000002 +0000");
        run_git_at(root, &["commit", "-q", "-m", "div-remote"], "1700000002 +0000");
        let div_remote = run_git(root, &["rev-parse", "HEAD"]);
        run_git(root, &["update-ref", "refs/remotes/origin/old", &div_remote]);
        fs::write(root.join("d.txt"), "dl\n").unwrap();
        run_git_at(root, &["add", "."], "1700000003 +0000");
        run_git_at(root, &["commit", "-q", "-m", "div-local"], "1700000003 +0000");
        let div_local = run_git(root, &["rev-parse", "HEAD"]);

        run_git(root, &["checkout", "-q", "-b", "topic", &base]);
        fs::write(root.join("t.txt"), "t1\n").unwrap();
        run_git_at(root, &["add", "."], "1700000010 +0000");
        run_git_at(root, &["commit", "-q", "-m", "t1"], "1700000010 +0000");
        let t1 = run_git(root, &["rev-parse", "HEAD"]);

        run_git(root, &["checkout", "-q", "main"]);
        assert!(should_spawn_head_preview(root, &cancel));

        // Clean HEAD: diverged remote boundary is OnRemote; sibling local commits are NotOnHead.
        let (_, clean_ed) = collect_local_branches_stream(root, None);
        let clean_ed = clean_ed.unwrap();
        assert_eq!(clean_ed.block_reason(&base), Some(CommitEditBlockReason::OnRemote));
        assert_eq!(clean_ed.block_reason(&div_remote), Some(CommitEditBlockReason::OnRemote));
        assert_eq!(clean_ed.block_reason(&div_local), Some(CommitEditBlockReason::NotOnHead));
        assert_eq!(clean_ed.block_reason(&t1), Some(CommitEditBlockReason::NotOnHead));

        // Merge commit on HEAD: HEAD itself is editable, unpushed ancestors are MergeInRebaseRange.
        fs::write(root.join("m.txt"), "m1\n").unwrap();
        run_git_at(root, &["add", "."], "1700000020 +0000");
        run_git_at(root, &["commit", "-q", "-m", "m1"], "1700000020 +0000");
        let m1 = run_git(root, &["rev-parse", "HEAD"]);
        run_git_at(root, &["merge", "-q", "--no-ff", "-m", "merge topic", "topic"], "1700000030 +0000");
        let merge_head = run_git(root, &["rev-parse", "HEAD"]);

        let (_, merge_ed) = collect_local_branches_stream(root, None);
        let merge_ed = merge_ed.unwrap();
        assert_eq!(merge_ed.block_reason(&merge_head), None);
        assert_eq!(merge_ed.block_reason(&m1), Some(CommitEditBlockReason::MergeInRebaseRange));
        assert_eq!(merge_ed.block_reason(&t1), Some(CommitEditBlockReason::MergeInRebaseRange));
        assert_eq!(merge_ed.block_reason(&base), Some(CommitEditBlockReason::OnRemote));
        assert_eq!(merge_ed.block_reason(&div_local), Some(CommitEditBlockReason::NotOnHead));

        // Local-tracking `@{u}` resolves outside `refs/remotes/` and triggers fallback editability.
        run_git(root, &["config", "branch.main.remote", "."]);
        run_git(root, &["config", "branch.main.merge", "refs/heads/topic"]);
        assert_eq!(
            classify_tracking_ref(root, "@{u}", &cancel).unwrap(),
            TrackingRefScope::OutsideRemotes
        );
        assert!(!inspect_local_branches_remote_scope(root, &cancel)
            .unwrap()
            .covered_by_remotes());
        let (_, local_up_ed) = collect_local_branches_stream(root, None);
        let local_up_ed = local_up_ed.unwrap();
        assert_eq!(local_up_ed.block_reason(&merge_head), None);
        assert_eq!(local_up_ed.block_reason(&t1), Some(CommitEditBlockReason::OnRemote));

        // Detached HEAD observes the current commit SHA rather than reusing a stale value.
        run_git(root, &["checkout", "-q", "--detach", &t1]);
        let detached_tips = list_local_branch_tips(root, true, &cancel).unwrap().unwrap();
        assert_eq!(detached_tips[0].short_name, "HEAD");
        assert!(detached_tips[0].is_head);
        assert_eq!(detached_tips[0].sha, t1);
    }

    #[test]
    fn build_header_rows_places_android_repo_first_and_detects_ancestor_dot_repo() {
        let repo_top = PathBuf::from("/ws/android");
        let parent = PathBuf::from("/ws/parent");
        let sub = SubmoduleInfo {
            rel_path: PathBuf::from("ext/foo"),
            abs_path: PathBuf::from("/ws/proj/ext/foo"),
            dirty: true,
        };
        let rows = build_header_rows(Some(repo_top.clone()), true, Some(parent.clone()), &[sub.clone()]);
        assert_eq!(
            rows,
            vec![
                GitLogRow::AndroidRepo(repo_top.clone()),
                GitLogRow::AllSubmodules,
                GitLogRow::LocalChanges,
                GitLogRow::ParentRepo(parent),
                GitLogRow::DirtySubmodule(sub),
                GitLogRow::SubmodulesMenu,
            ]
        );
        assert_eq!(
            rows[0].stable_key(),
            format!("android_repo:{}", repo_top.display())
        );
        assert!(rows[0].is_selectable());
        assert_eq!(rows[0].diff_target(), None);

        // Preview for AndroidRepo does not invoke git and describes the workspace.
        let cancel = LfsCancelToken::new();
        let preview = load_row_preview(Path::new("/nonexistent"), &rows[0], &[], &cancel);
        assert!(preview.contains(&repo_top.display().to_string()));
        assert!(preview.contains("Enter"));

        // End-to-end detection: `.repo/` in an ancestor directory adds AndroidRepo first.
        let ws = tempfile::tempdir().unwrap();
        let ws_canon = crate::git_vcs::normalize_canonical_path(
            ws.path().canonicalize().unwrap_or_else(|_| ws.path().to_path_buf()),
        );
        fs::create_dir(ws.path().join(".repo")).unwrap();
        let project = ws.path().join("frameworks").join("support");
        fs::create_dir_all(&project).unwrap();
        run_git(&project, &["init", "-q"]);
        fs::write(project.join("a.txt"), "hello\n").unwrap();
        run_git(&project, &["add", "."]);
        run_git(&project, &["commit", "-q", "-m", "initial"]);

        let clean = load_git_log(&project, None).unwrap();
        assert_eq!(clean.rows.first(), Some(&GitLogRow::AndroidRepo(ws_canon.clone())));
        assert!(matches!(clean.rows.get(1), Some(GitLogRow::Commit(_))));

        // Dirty project still keeps AndroidRepo as row 0 ahead of LocalChanges.
        fs::write(project.join("a.txt"), "modified\n").unwrap();
        let dirty = load_git_log(&project, None).unwrap();
        assert_eq!(dirty.rows.first(), Some(&GitLogRow::AndroidRepo(ws_canon.clone())));
        assert_eq!(dirty.rows.get(1), Some(&GitLogRow::LocalChanges));

        // Streaming loader emits an early Meta with AndroidRepo as its very first event
        // (before git log commits or dirty status), including when scoped to a subdir,
        // and follows up with dirty status once `is_repo_dirty` finishes.
        let sub_dir = project.join("sub");
        fs::create_dir_all(&sub_dir).unwrap();
        let handle = spawn_git_log_stream_with_mode(
            crate::RepaintNotifier::new(),
            project.clone(),
            Some(PathBuf::from("sub")),
            GitLogMode::Standard,
        );
        let mut first_event_was_android_meta = false;
        let mut saw_first = false;
        let mut saw_dirty_with_android_repo = false;
        while let Ok(ev) = handle.rx.recv() {
            if !saw_first {
                saw_first = true;
                first_event_was_android_meta = matches!(
                    &ev,
                    GitLogEvent::Meta {
                        android_repo: Some(top),
                        main_dirty: false,
                        parent_repo: None,
                        submodules,
                    } if top == &ws_canon && submodules.is_empty()
                );
            }
            match ev {
                GitLogEvent::Meta {
                    android_repo,
                    main_dirty: true,
                    ..
                } if android_repo.as_ref() == Some(&ws_canon) => {
                    saw_dirty_with_android_repo = true;
                }
                GitLogEvent::Done { .. } | GitLogEvent::Error(_) => break,
                _ => {}
            }
        }
        assert!(
            first_event_was_android_meta,
            "expected early AndroidRepo Meta before git log commits or dirty status"
        );
        assert!(
            saw_dirty_with_android_repo,
            "expected follow-up Meta with main_dirty == true and preserved android_repo"
        );

        // Clean Android repo without parent or submodules emits exactly one Meta event
        // (early AndroidRepo Meta only, suppressing the redundant second Meta).
        run_git(&project, &["checkout", "--", "a.txt"]);
        let clean_handle = spawn_git_log_stream_with_mode(
            crate::RepaintNotifier::new(),
            project.clone(),
            None,
            GitLogMode::Standard,
        );
        let mut clean_meta_count = 0usize;
        let mut clean_first_was_android_meta = false;
        let mut clean_saw_first = false;
        while let Ok(ev) = clean_handle.rx.recv() {
            if !clean_saw_first {
                clean_saw_first = true;
                clean_first_was_android_meta = matches!(
                    &ev,
                    GitLogEvent::Meta {
                        android_repo: Some(top),
                        main_dirty: false,
                        parent_repo: None,
                        submodules,
                    } if top == &ws_canon && submodules.is_empty()
                );
            }
            match ev {
                GitLogEvent::Meta { .. } => clean_meta_count += 1,
                GitLogEvent::Done { .. } | GitLogEvent::Error(_) => break,
                _ => {}
            }
        }
        assert!(clean_first_was_android_meta);
        assert_eq!(
            clean_meta_count, 1,
            "clean Android repo should not emit a duplicate no-op Meta event"
        );

        // Android repo checkouts where `.git` is a symlink into `.repo/projects/...`
        // (matching real `repo` workspaces such as androidx/frameworks/support) still
        // resolve the enclosing workspace root.
        #[cfg(unix)]
        {
            let linked_proj = ws.path().join("packages").join("linked");
            let git_store = ws
                .path()
                .join(".repo")
                .join("projects")
                .join("packages")
                .join("linked.git");
            fs::create_dir_all(&linked_proj).unwrap();
            fs::create_dir_all(git_store.parent().unwrap()).unwrap();
            run_git(&linked_proj, &["init", "-q"]);
            fs::rename(linked_proj.join(".git"), &git_store).unwrap();
            std::os::unix::fs::symlink(
                Path::new("../../.repo/projects/packages/linked.git"),
                linked_proj.join(".git"),
            )
            .unwrap();
            fs::write(linked_proj.join("x.txt"), "x\n").unwrap();
            run_git(&linked_proj, &["add", "."]);
            run_git(&linked_proj, &["commit", "-q", "-m", "linked init"]);

            let linked_log = load_git_log(&linked_proj, None).unwrap();
            assert_eq!(
                linked_log.rows.first(),
                Some(&GitLogRow::AndroidRepo(ws_canon.clone()))
            );
            assert!(matches!(linked_log.rows.get(1), Some(GitLogRow::Commit(_))));
        }

        // Standalone git repo without `.repo/` in ancestors omits AndroidRepo.
        let standalone = tempfile::tempdir().unwrap();
        run_git(standalone.path(), &["init", "-q"]);
        fs::write(standalone.path().join("b.txt"), "hi\n").unwrap();
        run_git(standalone.path(), &["add", "."]);
        run_git(standalone.path(), &["commit", "-q", "-m", "init"]);
        let plain = load_git_log(standalone.path(), None).unwrap();
        assert!(!plain.rows.iter().any(|r| matches!(r, GitLogRow::AndroidRepo(_))));
    }
}
