use std::cell::RefCell;
use std::collections::hash_map::RandomState;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs::{self, File, Metadata, OpenOptions};
use std::hash::BuildHasher;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::thread;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use eframe::egui;
use rayon::prelude::*;

use crate::diff_engine::{count_single_file_delta, diff_file_pair_delta};
use crate::filters::{default_file_filters, CompiledFileFilters};
use crate::text_buf::read_chunk_full;
use crate::tree_list::{run_bounded_par_for_each, LineDeltaBatcher, LineDeltaMsg};

const COMPARE_BUF_BYTES: usize = 64 * 1024;
const AUTO_EXPAND_LIMIT: usize = 200;

const MASK_SAME: u8 = 1 << 0;
const MASK_MODIFIED: u8 = 1 << 1;
const MASK_LEFT_ONLY: u8 = 1 << 2;
const MASK_RIGHT_ONLY: u8 = 1 << 3;

thread_local! {
    static COMPARE_BUFS: RefCell<(Vec<u8>, Vec<u8>)> = RefCell::new((
        vec![0u8; COMPARE_BUF_BYTES],
        vec![0u8; COMPARE_BUF_BYTES],
    ));
}

#[derive(Clone, Debug)]
pub struct DirCompareOptions {
    pub quick_stat: bool,
    pub file_filters: Arc<CompiledFileFilters>,
}

impl Default for DirCompareOptions {
    fn default() -> Self {
        Self {
            quick_stat: false,
            file_filters: Arc::new(CompiledFileFilters::compile(&default_file_filters())),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EntryStatus {
    Same,
    Modified,
    LeftOnly,
    RightOnly,
    TypeMismatch,
    Error(String),
}

impl EntryStatus {
    pub fn label(&self) -> &str {
        match self {
            Self::Same => "Same",
            Self::Modified => "Modified",
            Self::LeftOnly => "Left only",
            Self::RightOnly => "Right only",
            Self::TypeMismatch => "Type mismatch",
            Self::Error(_) => "Error",
        }
    }
}

#[derive(Clone, Debug)]
pub struct DirNode {
    pub name: String,
    pub rel_path: PathBuf,
    pub is_dir: bool,
    pub status: EntryStatus,
    pub left_size: Option<u64>,
    pub right_size: Option<u64>,
    pub children: Vec<DirNode>,
    pub lazy_one_side: bool,
    descendant_mask: u8,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct DirCounts {
    pub same: usize,
    pub modified: usize,
    pub left_only: usize,
    pub right_only: usize,
    pub errors: usize,
}

pub struct DirScanResult {
    pub nodes: Vec<DirNode>,
    pub counts: DirCounts,
    pub elapsed_ms: f32,
    pub cancelled: bool,
}

pub struct DirScanHandle {
    pub rx: Receiver<DirScanResult>,
    pub scanned: Arc<AtomicUsize>,
    pub cancel: Arc<AtomicBool>,
}

#[derive(Clone, Debug)]
pub struct DirFilter {
    pub show_same: bool,
    pub show_modified: bool,
    pub show_left_only: bool,
    pub show_right_only: bool,
    pub query: String,
}

impl Default for DirFilter {
    fn default() -> Self {
        Self {
            show_same: false,
            show_modified: true,
            show_left_only: true,
            show_right_only: true,
            query: String::new(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct FlatDirRow {
    pub rel_path: PathBuf,
    pub name: String,
    pub depth: usize,
    pub is_dir: bool,
    pub expanded: bool,
    pub status: EntryStatus,
    pub left_size: Option<u64>,
    pub right_size: Option<u64>,
}

pub fn spawn_dir_scan(
    ctx: egui::Context,
    left_root: PathBuf,
    right_root: PathBuf,
    options: DirCompareOptions,
) -> DirScanHandle {
    spawn_dir_scan_with_notifier(
        crate::RepaintNotifier::from_ctx(ctx),
        left_root,
        right_root,
        options,
    )
}

pub fn spawn_dir_scan_with_expanded(
    ctx: egui::Context,
    left_root: PathBuf,
    right_root: PathBuf,
    options: DirCompareOptions,
    expanded: HashSet<PathBuf>,
) -> DirScanHandle {
    spawn_dir_scan_inner(
        crate::RepaintNotifier::from_ctx(ctx),
        left_root,
        right_root,
        options,
        expanded,
    )
}

pub fn spawn_dir_scan_with_notifier(
    notifier: crate::RepaintNotifier,
    left_root: PathBuf,
    right_root: PathBuf,
    options: DirCompareOptions,
) -> DirScanHandle {
    spawn_dir_scan_inner(notifier, left_root, right_root, options, HashSet::new())
}

fn spawn_dir_scan_inner(
    notifier: crate::RepaintNotifier,
    left_root: PathBuf,
    right_root: PathBuf,
    options: DirCompareOptions,
    expanded: HashSet<PathBuf>,
) -> DirScanHandle {
    let (tx, rx) = mpsc::channel();
    let scanned = Arc::new(AtomicUsize::new(0));
    let cancel = Arc::new(AtomicBool::new(false));
    let scanned_bg = Arc::clone(&scanned);
    let cancel_bg = Arc::clone(&cancel);

    thread::Builder::new()
        .name("contra-dir-scan".into())
        .spawn(move || {
            let started = Instant::now();
            let (mut nodes, mut cancelled) = match scan_pair(
                &left_root,
                &right_root,
                Path::new(""),
                &options,
                &scanned_bg,
                &cancel_bg,
            ) {
                Ok(nodes) => (nodes, false),
                Err(ScanError::Cancelled) => (Vec::new(), true),
                Err(ScanError::Message(msg)) => (
                    vec![DirNode {
                        name: crate::path_display_name(&left_root),
                        rel_path: PathBuf::new(),
                        is_dir: false,
                        status: EntryStatus::Error(msg),
                        left_size: None,
                        right_size: None,
                        children: Vec::new(),
                        lazy_one_side: false,
                        descendant_mask: 0,
                    }],
                    false,
                ),
            };
            if !cancelled && !expanded.is_empty() {
                // Populate previously expanded one-sided subtrees in ascending depth
                // order so parents exist before nested paths are visited, and keep
                // filesystem reads off the UI thread during rescans.
                let mut expanded_sorted: Vec<PathBuf> = expanded.into_iter().collect();
                expanded_sorted.sort_by_key(|p| p.components().count());
                for rel in &expanded_sorted {
                    if cancel_bg.load(Ordering::Relaxed) {
                        nodes.clear();
                        cancelled = true;
                        break;
                    }
                    let Some(is_left) = lazy_one_side_side(&nodes, rel) else {
                        continue;
                    };
                    match read_one_side_children_cancellable(
                        rel,
                        is_left,
                        &left_root,
                        &right_root,
                        &options.file_filters,
                        &cancel_bg,
                        Some(&scanned_bg),
                    ) {
                        Some(result) => {
                            apply_one_side_children(&mut nodes, rel, result);
                        }
                        None => {
                            nodes.clear();
                            cancelled = true;
                            break;
                        }
                    }
                }
            }
            let mut counts = DirCounts::default();
            tally_counts(&nodes, &mut counts);
            let result = DirScanResult {
                nodes,
                counts,
                elapsed_ms: started.elapsed().as_secs_f32() * 1000.0,
                cancelled,
            };
            let _ = tx.send(result);
            notifier.request_repaint();
        })
        .expect("failed to spawn directory scan thread");

    DirScanHandle { rx, scanned, cancel }
}

#[cfg(test)]
pub fn compare_dirs_sync(
    left_root: &Path,
    right_root: &Path,
    options: DirCompareOptions,
) -> Vec<DirNode> {
    let scanned = AtomicUsize::new(0);
    let cancel = AtomicBool::new(false);
    match scan_pair(left_root, right_root, Path::new(""), &options, &scanned, &cancel) {
        Ok(nodes) => nodes,
        Err(ScanError::Cancelled) => panic!("unexpected cancellation in sync compare"),
        Err(ScanError::Message(msg)) => panic!("compare_dirs_sync failed: {msg}"),
    }
}

/// Returns `Some(is_left)` when `target_rel` refers to an unexpanded lazy
/// one-sided directory (`true` for left-only, `false` for right-only).
pub(crate) fn lazy_one_side_side(nodes: &[DirNode], target_rel: &Path) -> Option<bool> {
    for node in nodes {
        if node.rel_path == target_rel {
            return node
                .lazy_one_side
                .then_some(node.status == EntryStatus::LeftOnly);
        }
        if node.is_dir
            && !node.rel_path.as_os_str().is_empty()
            && target_rel.starts_with(&node.rel_path)
        {
            if let Some(is_left) = lazy_one_side_side(&node.children, target_rel) {
                return Some(is_left);
            }
        }
    }
    None
}

/// Reads one directory level for an unmatched subtree so callers can perform the
/// directory traversal off the UI thread and merge the result with
/// [`apply_one_side_children`]. Returns `None` when `cancel` is triggered.
pub(crate) fn read_one_side_children_cancellable(
    rel_path: &Path,
    is_left: bool,
    left_root: &Path,
    right_root: &Path,
    file_filters: &CompiledFileFilters,
    cancel: &AtomicBool,
    scanned: Option<&AtomicUsize>,
) -> Option<Result<Vec<DirNode>, String>> {
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    let dir_path = if is_left {
        left_root.join(rel_path)
    } else {
        right_root.join(rel_path)
    };
    match read_dir_names_cancellable(&dir_path, file_filters, cancel) {
        Ok(Some((names, item_errors))) => {
            let mut children = Vec::with_capacity(names.len() + item_errors.len());
            for os_name in names {
                if cancel.load(Ordering::Relaxed) {
                    return None;
                }
                if let Some(counter) = scanned {
                    counter.fetch_add(1, Ordering::Relaxed);
                }
                let name = os_name.to_string_lossy().into_owned();
                let child_rel = rel_path.join(&os_name);
                children.push(single_side_node(
                    name,
                    child_rel,
                    &dir_path.join(&os_name),
                    is_left,
                ));
            }
            for (i, err) in item_errors.into_iter().enumerate() {
                children.push(item_error_node(
                    if is_left { "left" } else { "right" },
                    rel_path,
                    i,
                    err,
                ));
            }
            sort_nodes(&mut children);
            Some(Ok(children))
        }
        Ok(None) => None,
        Err(err) => Some(Err(err.to_string())),
    }
}

#[cfg(test)]
pub(crate) fn read_one_side_children(
    rel_path: &Path,
    is_left: bool,
    left_root: &Path,
    right_root: &Path,
    file_filters: &CompiledFileFilters,
) -> Result<Vec<DirNode>, String> {
    let cancel = AtomicBool::new(false);
    read_one_side_children_cancellable(
        rel_path,
        is_left,
        left_root,
        right_root,
        file_filters,
        &cancel,
        None,
    )
    .expect("uncancelled read returns a result")
}

/// Applies the loaded entries for a lazy one-sided directory and recomputes
/// `descendant_mask` on every ancestor so filter visibility reflects newly
/// discovered statuses (including read errors).
pub(crate) fn apply_one_side_children(
    nodes: &mut [DirNode],
    target_rel: &Path,
    result: Result<Vec<DirNode>, String>,
) -> bool {
    let mut pending = Some(result);
    apply_one_side_children_inner(nodes, target_rel, &mut pending)
}

fn apply_one_side_children_inner(
    nodes: &mut [DirNode],
    target_rel: &Path,
    pending: &mut Option<Result<Vec<DirNode>, String>>,
) -> bool {
    for node in nodes {
        if node.rel_path == target_rel {
            if !node.lazy_one_side {
                return false;
            }
            let Some(result) = pending.take() else {
                return false;
            };
            node.lazy_one_side = false;
            match result {
                Ok(children) => {
                    node.descendant_mask = children_mask(&children);
                    node.children = children;
                }
                Err(err) => {
                    node.status = EntryStatus::Error(err);
                    node.descendant_mask = 0;
                    node.children.clear();
                }
            }
            return true;
        }
        if node.is_dir
            && !node.rel_path.as_os_str().is_empty()
            && target_rel.starts_with(&node.rel_path)
            && apply_one_side_children_inner(&mut node.children, target_rel, pending)
        {
            node.descendant_mask = children_mask(&node.children);
            return true;
        }
    }
    false
}

/// Populates one directory level for an unmatched subtree on demand so scanning
/// does not traverse massive single-sided directories (such as build outputs).
#[cfg(test)]
pub fn populate_one_side_children(
    nodes: &mut [DirNode],
    target_rel: &Path,
    left_root: &Path,
    right_root: &Path,
    file_filters: &CompiledFileFilters,
) -> bool {
    let Some(is_left) = lazy_one_side_side(nodes, target_rel) else {
        return false;
    };
    let result = read_one_side_children(target_rel, is_left, left_root, right_root, file_filters);
    apply_one_side_children(nodes, target_rel, result)
}

pub fn collect_changed_dir_paths(nodes: &[DirNode], out: &mut HashSet<PathBuf>) {
    for node in nodes {
        if out.len() >= AUTO_EXPAND_LIMIT {
            return;
        }
        if node.is_dir && matches!(node.status, EntryStatus::Modified | EntryStatus::Error(_)) {
            out.insert(node.rel_path.clone());
            collect_changed_dir_paths(&node.children, out);
        }
    }
}

/// Collects every directory path in `nodes` together with the subset that is
/// still `lazy_one_side` (children not yet loaded) so rescan/expand pruning can
/// retain expanded descendants nested under not-yet-loaded lazy folders.
pub(crate) fn collect_dir_and_lazy_paths(
    nodes: &[DirNode],
    dirs: &mut HashSet<PathBuf>,
    lazy: &mut HashSet<PathBuf>,
) {
    for node in nodes {
        if node.is_dir {
            dirs.insert(node.rel_path.clone());
            if node.lazy_one_side {
                lazy.insert(node.rel_path.clone());
            }
            collect_dir_and_lazy_paths(&node.children, dirs, lazy);
        }
    }
}

pub fn flatten_tree(
    nodes: &[DirNode],
    expanded: &HashSet<PathBuf>,
    filter: &DirFilter,
) -> Vec<FlatDirRow> {
    let query = filter.query.trim().to_lowercase();
    let mut rows = Vec::new();
    flatten_slice(nodes, 0, expanded, filter, &query, &mut rows);
    rows
}

fn flatten_slice(
    nodes: &[DirNode],
    depth: usize,
    expanded: &HashSet<PathBuf>,
    filter: &DirFilter,
    query: &str,
    out: &mut Vec<FlatDirRow>,
) -> bool {
    let mut any_added = false;
    for node in nodes {
        let name_matches = query.is_empty() || node.name.to_lowercase().contains(query);
        let status_matches = matches_status(&node.status, filter);
        let is_expanded = node.is_dir && expanded.contains(&node.rel_path);

        if node.is_dir && !node.lazy_one_side {
            let insert_pos = out.len();
            // Push the parent slot ahead of recursing and drop it on miss to avoid O(N^2) vector shifts.
            out.push(FlatDirRow {
                rel_path: node.rel_path.clone(),
                name: node.name.clone(),
                depth,
                is_dir: true,
                expanded: is_expanded,
                status: node.status.clone(),
                left_size: None,
                right_size: None,
            });
            let child_visible = if is_expanded || !query.is_empty() {
                flatten_slice(&node.children, depth + 1, expanded, filter, query, out)
            } else {
                has_matching_descendant(node, filter, query)
            };
            let self_visible = if is_standalone_dir(node) {
                status_matches && name_matches
            } else {
                !query.is_empty()
                    && name_matches
                    && (node.descendant_mask & filter_mask(filter) != 0)
            };
            if child_visible || self_visible {
                out[insert_pos].expanded = is_expanded || (!query.is_empty() && child_visible);
                any_added = true;
            } else {
                out.pop();
            }
        } else if status_matches && name_matches {
            out.push(FlatDirRow {
                rel_path: node.rel_path.clone(),
                name: node.name.clone(),
                depth,
                is_dir: node.is_dir,
                expanded: is_expanded,
                status: node.status.clone(),
                left_size: node.left_size,
                right_size: node.right_size,
            });
            any_added = true;
        }
    }
    any_added
}

/// Returns `true` when a directory node can match filters on its own (an empty
/// folder, an unreadable error folder, or a one-sided folder) rather than being
/// a two-sided container whose visibility derives strictly from its descendants.
fn is_standalone_dir(node: &DirNode) -> bool {
    node.children.is_empty()
        || matches!(
            node.status,
            EntryStatus::LeftOnly | EntryStatus::RightOnly | EntryStatus::Error(_)
        )
}

fn status_bit(status: &EntryStatus) -> u8 {
    match status {
        EntryStatus::Same => MASK_SAME,
        EntryStatus::Modified | EntryStatus::TypeMismatch | EntryStatus::Error(_) => MASK_MODIFIED,
        EntryStatus::LeftOnly => MASK_LEFT_ONLY,
        EntryStatus::RightOnly => MASK_RIGHT_ONLY,
    }
}

fn filter_mask(filter: &DirFilter) -> u8 {
    let mut mask = 0u8;
    if filter.show_same {
        mask |= MASK_SAME;
    }
    if filter.show_modified {
        mask |= MASK_MODIFIED;
    }
    if filter.show_left_only {
        mask |= MASK_LEFT_ONLY;
    }
    if filter.show_right_only {
        mask |= MASK_RIGHT_ONLY;
    }
    mask
}

fn children_mask(children: &[DirNode]) -> u8 {
    children.iter().fold(0u8, |acc, c| {
        let own_bit = if c.is_dir && !c.lazy_one_side && !is_standalone_dir(c) {
            0
        } else {
            status_bit(&c.status)
        };
        acc | own_bit | c.descendant_mask
    })
}

fn has_matching_descendant(node: &DirNode, filter: &DirFilter, query: &str) -> bool {
    let fmask = filter_mask(filter);
    if node.descendant_mask & fmask == 0 {
        return false;
    }
    if query.is_empty() {
        return true;
    }
    node.children.iter().any(|child| {
        let child_self_matches =
            if child.is_dir && !child.lazy_one_side && !is_standalone_dir(child) {
                (child.descendant_mask & fmask != 0) && child.name.to_lowercase().contains(query)
            } else {
                matches_status(&child.status, filter) && child.name.to_lowercase().contains(query)
            };
        child_self_matches || has_matching_descendant(child, filter, query)
    })
}

fn matches_status(status: &EntryStatus, filter: &DirFilter) -> bool {
    status_bit(status) & filter_mask(filter) != 0
}

enum ScanError {
    Cancelled,
    Message(String),
}

fn scan_pair(
    left_dir: &Path,
    right_dir: &Path,
    rel_prefix: &Path,
    options: &DirCompareOptions,
    scanned: &AtomicUsize,
    cancel: &AtomicBool,
) -> Result<Vec<DirNode>, ScanError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(ScanError::Cancelled);
    }
    let (left_names, left_errs) = read_dir_names(left_dir, &options.file_filters)
        .map_err(|err| ScanError::Message(format!("left: {err}")))?;
    let (right_names, right_errs) = read_dir_names(right_dir, &options.file_filters)
        .map_err(|err| ScanError::Message(format!("right: {err}")))?;

    let mut presence: HashMap<OsString, (bool, bool)> =
        HashMap::with_capacity(left_names.len().max(right_names.len()));
    for name in left_names {
        presence.entry(name).or_default().0 = true;
    }
    for name in right_names {
        presence.entry(name).or_default().1 = true;
    }

    let entries: Vec<_> = presence.into_iter().collect();
    let mut nodes: Vec<DirNode> = entries
        .into_par_iter()
        .map(|(os_name, (in_left, in_right))| {
            if cancel.load(Ordering::Relaxed) {
                return Err(ScanError::Cancelled);
            }
            scanned.fetch_add(1, Ordering::Relaxed);
            let name = os_name.to_string_lossy().into_owned();
            let rel_path = rel_prefix.join(&os_name);
            let left_opt = in_left.then(|| left_dir.join(&os_name));
            let right_opt = in_right.then(|| right_dir.join(&os_name));
            compare_entry(name, rel_path, left_opt, right_opt, options, scanned, cancel)
        })
        .collect::<Result<Vec<DirNode>, ScanError>>()?;
    if cancel.load(Ordering::Relaxed) {
        return Err(ScanError::Cancelled);
    }
    for (i, err) in left_errs.into_iter().enumerate() {
        nodes.push(item_error_node("left", rel_prefix, i, err));
    }
    for (i, err) in right_errs.into_iter().enumerate() {
        nodes.push(item_error_node("right", rel_prefix, i, err));
    }
    sort_nodes(&mut nodes);
    Ok(nodes)
}

fn compare_entry(
    name: String,
    rel_path: PathBuf,
    left_opt: Option<PathBuf>,
    right_opt: Option<PathBuf>,
    options: &DirCompareOptions,
    scanned: &AtomicUsize,
    cancel: &AtomicBool,
) -> Result<DirNode, ScanError> {
    match (left_opt, right_opt) {
        (Some(lp), None) => Ok(single_side_node(name, rel_path, &lp, true)),
        (None, Some(rp)) => Ok(single_side_node(name, rel_path, &rp, false)),
        (Some(lp), Some(rp)) => {
            let (lm, rm) = match (resolve_file_metadata(&lp), resolve_file_metadata(&rp)) {
                (Ok(l), Ok(r)) => (l, r),
                (Err(e), _) | (_, Err(e)) => {
                    return Ok(DirNode {
                        name,
                        rel_path,
                        is_dir: false,
                        status: EntryStatus::Error(e.to_string()),
                        left_size: None,
                        right_size: None,
                        children: Vec::new(),
                        lazy_one_side: false,
                        descendant_mask: 0,
                    });
                }
            };
            let lt = lm.file_type();
            let rt = rm.file_type();
            if lt.is_dir() && rt.is_dir() {
                match scan_pair(&lp, &rp, &rel_path, options, scanned, cancel) {
                    Ok(children) => {
                        let mask = children_mask(&children);
                        let has_diff = children.iter().any(|c| c.status != EntryStatus::Same);
                        Ok(DirNode {
                            name,
                            rel_path,
                            is_dir: true,
                            status: if has_diff {
                                EntryStatus::Modified
                            } else {
                                EntryStatus::Same
                            },
                            left_size: None,
                            right_size: None,
                            children,
                            lazy_one_side: false,
                            descendant_mask: mask,
                        })
                    }
                    Err(ScanError::Cancelled) => Err(ScanError::Cancelled),
                    Err(ScanError::Message(msg)) => Ok(DirNode {
                        name,
                        rel_path,
                        is_dir: true,
                        status: EntryStatus::Error(msg),
                        left_size: None,
                        right_size: None,
                        children: Vec::new(),
                        lazy_one_side: false,
                        descendant_mask: 0,
                    }),
                }
            } else if lt.is_file() && rt.is_file() {
                let status = compare_files(&lp, &lm, &rp, &rm, options.quick_stat, cancel)
                    .ok_or(ScanError::Cancelled)?;
                Ok(DirNode {
                    name,
                    rel_path,
                    is_dir: false,
                    status,
                    left_size: Some(lm.len()),
                    right_size: Some(rm.len()),
                    children: Vec::new(),
                    lazy_one_side: false,
                    descendant_mask: 0,
                })
            } else if lt.is_symlink() && rt.is_symlink() {
                let status = match (fs::read_link(&lp), fs::read_link(&rp)) {
                    (Ok(a), Ok(b)) if a == b => EntryStatus::Same,
                    (Ok(_), Ok(_)) => EntryStatus::Modified,
                    (Err(e), _) | (_, Err(e)) => EntryStatus::Error(e.to_string()),
                };
                Ok(DirNode {
                    name,
                    rel_path,
                    is_dir: false,
                    status,
                    left_size: None,
                    right_size: None,
                    children: Vec::new(),
                    lazy_one_side: false,
                    descendant_mask: 0,
                })
            } else if let Some(status) = compare_special_files(&lm, &rm) {
                Ok(DirNode {
                    name,
                    rel_path,
                    is_dir: false,
                    status,
                    left_size: None,
                    right_size: None,
                    children: Vec::new(),
                    lazy_one_side: false,
                    descendant_mask: 0,
                })
            } else {
                Ok(DirNode {
                    name,
                    rel_path,
                    is_dir: false,
                    status: EntryStatus::TypeMismatch,
                    left_size: lt.is_file().then_some(lm.len()),
                    right_size: rt.is_file().then_some(rm.len()),
                    children: Vec::new(),
                    lazy_one_side: false,
                    descendant_mask: 0,
                })
            }
        }
        (None, None) => unreachable!(),
    }
}

/// Compares non-regular Unix special files (FIFOs, sockets, device nodes) of
/// matching kinds so matching special files are not misclassified as type mismatches.
#[cfg(unix)]
fn compare_special_files(lm: &Metadata, rm: &Metadata) -> Option<EntryStatus> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let lt = lm.file_type();
    let rt = rm.file_type();
    if (lt.is_fifo() && rt.is_fifo()) || (lt.is_socket() && rt.is_socket()) {
        Some(EntryStatus::Same)
    } else if (lt.is_block_device() && rt.is_block_device())
        || (lt.is_char_device() && rt.is_char_device())
    {
        if lm.rdev() == rm.rdev() {
            Some(EntryStatus::Same)
        } else {
            Some(EntryStatus::Modified)
        }
    } else {
        None
    }
}

#[cfg(not(unix))]
fn compare_special_files(_lm: &Metadata, _rm: &Metadata) -> Option<EntryStatus> {
    None
}

fn resolve_file_metadata(path: &Path) -> io::Result<Metadata> {
    // Follow symlinks targeting regular files so tools that stage working-tree symlinks
    // (such as `git difftool -d` and `git-meld`) compare file contents, while keeping
    // symlink metadata for directories (avoiding traversal cycles), special files, and
    // dangling links while surfacing unexpected errors such as permission denied or loops.
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        match fs::metadata(path) {
            Ok(target) if target.file_type().is_file() => return Ok(target),
            Ok(_) => {}
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) => {}
            Err(err) => return Err(err),
        }
    }
    Ok(meta)
}

fn single_side_node(name: String, rel_path: PathBuf, path: &Path, is_left: bool) -> DirNode {
    match resolve_file_metadata(path) {
        Ok(meta) => {
            let is_dir = meta.file_type().is_dir();
            let size = meta.file_type().is_file().then_some(meta.len());
            DirNode {
                name,
                rel_path,
                is_dir,
                status: if is_left {
                    EntryStatus::LeftOnly
                } else {
                    EntryStatus::RightOnly
                },
                left_size: is_left.then_some(size).flatten(),
                right_size: (!is_left).then_some(size).flatten(),
                children: Vec::new(),
                lazy_one_side: is_dir,
                descendant_mask: 0,
            }
        }
        Err(err) => DirNode {
            name,
            rel_path,
            is_dir: false,
            status: EntryStatus::Error(err.to_string()),
            left_size: None,
            right_size: None,
            children: Vec::new(),
            lazy_one_side: false,
            descendant_mask: 0,
        },
    }
}

fn compare_files(
    left: &Path,
    left_meta: &Metadata,
    right: &Path,
    right_meta: &Metadata,
    quick_stat: bool,
    cancel: &AtomicBool,
) -> Option<EntryStatus> {
    if left_meta.len() != right_meta.len() {
        return Some(EntryStatus::Modified);
    }
    if left_meta.len() == 0 || same_inode(left_meta, right_meta) {
        return Some(EntryStatus::Same);
    }
    if quick_stat {
        if let (Ok(lt), Ok(rt)) = (left_meta.modified(), right_meta.modified()) {
            if lt == rt {
                return Some(EntryStatus::Same);
            }
        }
    }
    match files_equal_bytes(left, right, cancel) {
        Ok(Some(true)) => Some(EntryStatus::Same),
        Ok(Some(false)) => Some(EntryStatus::Modified),
        Ok(None) => None,
        Err(err) => Some(EntryStatus::Error(err.to_string())),
    }
}

#[cfg(unix)]
fn same_inode(a: &Metadata, b: &Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    a.dev() == b.dev() && a.ino() == b.ino()
}

#[cfg(not(unix))]
fn same_inode(_a: &Metadata, _b: &Metadata) -> bool {
    false
}

fn files_equal_bytes(left: &Path, right: &Path, cancel: &AtomicBool) -> io::Result<Option<bool>> {
    let mut fl = File::open(left)?;
    let mut fr = File::open(right)?;
    COMPARE_BUFS.with(|cell| {
        let (bl, br) = &mut *cell.borrow_mut();
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Ok(None);
            }
            let nl = read_chunk_full(&mut fl, bl)?;
            let nr = read_chunk_full(&mut fr, br)?;
            if nl != nr || bl[..nl] != br[..nr] {
                return Ok(Some(false));
            }
            if nl == 0 {
                return Ok(Some(true));
            }
        }
    })
}

fn read_dir_names(
    dir: &Path,
    file_filters: &CompiledFileFilters,
) -> io::Result<(Vec<OsString>, Vec<io::Error>)> {
    let cancel = AtomicBool::new(false);
    read_dir_names_cancellable(dir, file_filters, &cancel)
        .map(|opt| opt.expect("uncancelled read_dir_names returns a result"))
}

fn read_dir_names_cancellable(
    dir: &Path,
    file_filters: &CompiledFileFilters,
    cancel: &AtomicBool,
) -> io::Result<Option<(Vec<OsString>, Vec<io::Error>)>> {
    let mut names = Vec::new();
    let mut errors = Vec::new();
    for item in fs::read_dir(dir)? {
        if cancel.load(Ordering::Relaxed) {
            return Ok(None);
        }
        match item {
            Ok(entry) => {
                let name = entry.file_name();
                if !file_filters.is_empty() && file_filters.is_filtered(&name.to_string_lossy()) {
                    continue;
                }
                names.push(name);
            }
            Err(err) => errors.push(err),
        }
    }
    Ok(Some((names, errors)))
}

fn sort_nodes(nodes: &mut [DirNode]) {
    nodes.sort_by(|a, b| b.is_dir.cmp(&a.is_dir).then_with(|| a.name.cmp(&b.name)));
}

fn item_error_node(side: &str, rel_prefix: &Path, index: usize, err: io::Error) -> DirNode {
    let label = format!("<{side} read error #{}>", index + 1);
    DirNode {
        rel_path: rel_prefix.join(&label),
        name: label,
        is_dir: false,
        status: EntryStatus::Error(err.to_string()),
        left_size: None,
        right_size: None,
        children: Vec::new(),
        lazy_one_side: false,
        descendant_mask: 0,
    }
}

pub(crate) fn tally_counts(nodes: &[DirNode], counts: &mut DirCounts) {
    for node in nodes {
        // Count unreadable non-root directories directly as errors rather than
        // recursing into their empty child lists.
        if node.is_dir && !node.lazy_one_side && !matches!(node.status, EntryStatus::Error(_)) {
            tally_counts(&node.children, counts);
            continue;
        }
        match node.status {
            EntryStatus::Same => counts.same += 1,
            EntryStatus::Modified | EntryStatus::TypeMismatch => counts.modified += 1,
            EntryStatus::LeftOnly => counts.left_only += 1,
            EntryStatus::RightOnly => counts.right_only += 1,
            EntryStatus::Error(_) => counts.errors += 1,
        }
    }
}

/// Resolves `rel_path` strictly inside `root`, rejecting empty paths or
/// parent/root traversal components so folder operations can never escape `root`.
pub fn checked_child_path(root: &Path, rel_path: &Path) -> Result<PathBuf, String> {
    let mut has_component = false;
    for comp in rel_path.components() {
        match comp {
            Component::Normal(_) => has_component = true,
            _ => {
                return Err(format!(
                    "Refusing unsafe relative path '{}'",
                    rel_path.display()
                ));
            }
        }
    }
    if !has_component {
        return Err("Refusing operation on empty relative path".into());
    }
    Ok(root.join(rel_path))
}

/// Deletes a file, symlink, or directory tree at `path`. Symlinks are unlinked
/// without touching their targets.
pub fn delete_entry(path: &Path) -> Result<(), String> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(format!("Failed to inspect {}: {err}", path.display())),
    };
    if meta.file_type().is_dir() {
        fs::remove_dir_all(path)
            .map_err(|err| format!("Failed to delete directory {}: {err}", path.display()))
    } else {
        fs::remove_file(path).map_err(|err| format!("Failed to delete {}: {err}", path.display()))
    }
}

/// Returns the canonicalized parent directory joined with the leaf entry name
/// (without dereferencing a leaf symlink) so symlink self-overwrite checks work
/// even for dangling symlinks and never confuse distinct symlinks sharing a target.
fn canonical_entry_identity(path: &Path) -> Option<PathBuf> {
    let name = path.file_name()?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    Some(fs::canonicalize(parent).ok()?.join(name))
}

/// Walks up `path`'s parents and returns the canonicalized path of the nearest
/// existing ancestor directory.
fn nearest_existing_canonical_ancestor(path: &Path) -> Option<PathBuf> {
    let mut cur = path.parent();
    while let Some(p) = cur {
        let probe = if p.as_os_str().is_empty() {
            Path::new(".")
        } else {
            p
        };
        if let Ok(canon) = fs::canonicalize(probe) {
            return Some(canon);
        }
        if p.as_os_str().is_empty() {
            break;
        }
        cur = p.parent();
    }
    None
}

const DEST_CHANGED_ERR: &str =
    "Destination changed on disk since the copy was requested; refresh and try again.";

/// Snapshot of a destination path's existence and directory status captured when
/// a copy is requested, used to reject concurrent destination changes before
/// overwriting or installing an entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExpectedDestState {
    pub exists: bool,
    pub is_dir: bool,
}

impl ExpectedDestState {
    fn from_metadata(meta: Option<&Metadata>) -> Self {
        Self {
            exists: meta.is_some(),
            is_dir: meta.is_some_and(|m| m.file_type().is_dir()),
        }
    }
}

fn inspect_dest_metadata(dst: &Path) -> Result<Option<Metadata>, String> {
    match fs::symlink_metadata(dst) {
        Ok(meta) => Ok(Some(meta)),
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(None)
        }
        Err(err) => Err(format!(
            "Failed to inspect destination {}: {err}",
            dst.display()
        )),
    }
}

fn check_expected_dest(
    dst_meta: Option<&Metadata>,
    expected_dst: Option<ExpectedDestState>,
) -> Result<(), String> {
    if let Some(expected) = expected_dst {
        if ExpectedDestState::from_metadata(dst_meta) != expected {
            return Err(DEST_CHANGED_ERR.into());
        }
    }
    Ok(())
}

/// Copies a file, symlink, or directory tree from `src` to `dst`, replacing any
/// existing entry at `dst` only after staging the copy in a sibling temporary path.
/// Rejects self-overwrite, unsupported special files, copying a directory into its
/// own descendant, and overwriting an ancestor directory that contains `src`.
///
/// Returns `Ok(None)` on a clean copy, or `Ok(Some(warning))` when `dst` was
/// successfully replaced but cleaning up the displaced backup entry failed.
#[cfg(test)]
pub fn copy_entry(src: &Path, dst: &Path) -> Result<Option<String>, String> {
    copy_entry_checked(src, dst, None)
}

/// Same as [`copy_entry`], additionally verifying `dst` against `expected_dst`
/// both before staging (to fail fast) and right before swapping `dst` in place.
#[cfg(test)]
pub fn copy_entry_checked(
    src: &Path,
    dst: &Path,
    expected_dst: Option<ExpectedDestState>,
) -> Result<Option<String>, String> {
    copy_entry_checked_with_source(src, dst, None, expected_dst)
}

/// Same as `copy_entry_checked`, additionally verifying that `src`'s directory
/// status matches `expected_src_is_dir` captured when the copy was requested.
pub fn copy_entry_checked_with_source(
    src: &Path,
    dst: &Path,
    expected_src_is_dir: Option<bool>,
    expected_dst: Option<ExpectedDestState>,
) -> Result<Option<String>, String> {
    let src_meta = fs::symlink_metadata(src)
        .map_err(|err| format!("Failed to inspect source {}: {err}", src.display()))?;
    let ft = src_meta.file_type();
    if let Some(expected_dir) = expected_src_is_dir {
        if ft.is_dir() != expected_dir {
            return Err(
                "Source changed type on disk since the copy was requested; refresh and try again."
                    .into(),
            );
        }
    }
    if !(ft.is_file() || ft.is_dir() || ft.is_symlink()) {
        return Err(format!(
            "Cannot copy special file type at {}",
            src.display()
        ));
    }
    if ft.is_file() {
        File::open(src)
            .map_err(|err| format!("Failed to open source {}: {err}", src.display()))?;
    } else if ft.is_dir() {
        fs::read_dir(src)
            .map_err(|err| format!("Failed to read source directory {}: {err}", src.display()))?;
    }
    let src_id = canonical_entry_identity(src);
    let dst_id = canonical_entry_identity(dst);
    if let (Some(src_id), Some(dst_id)) = (&src_id, &dst_id) {
        if src_id == dst_id {
            return Err("Source and destination refer to the same path.".into());
        }
    }
    if ft.is_dir() {
        if let (Ok(src_canon), Some(ancestor_canon)) = (
            fs::canonicalize(src),
            nearest_existing_canonical_ancestor(dst),
        ) {
            if ancestor_canon.starts_with(&src_canon) {
                return Err(format!(
                    "Cannot copy directory {} inside itself ({})",
                    src.display(),
                    dst.display()
                ));
            }
        }
    }
    let dst_meta = inspect_dest_metadata(dst)?;
    check_expected_dest(dst_meta.as_ref(), expected_dst)?;
    if dst_meta.as_ref().is_some_and(|m| m.file_type().is_dir()) {
        if let (Some(src_id), Ok(dst_canon)) = (&src_id, fs::canonicalize(dst)) {
            if src_id.starts_with(&dst_canon) {
                return Err(format!(
                    "Cannot overwrite directory {} because it contains source {}",
                    dst.display(),
                    src.display()
                ));
            }
        }
    }
    let dst_parent = dst
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(dst_parent).map_err(|err| {
        format!(
            "Failed to create parent directory {}: {err}",
            dst_parent.display()
        )
    })?;

    // Stage the full copy into a sibling temporary path first so a mid-copy failure
    // (disk full, deep permission error, unsupported special file) leaves `dst` intact.
    let staged = stage_copy_sibling(src, dst_parent, &src_meta)?;
    let dst_meta = match inspect_dest_metadata(dst) {
        Ok(meta) => meta,
        Err(err) => {
            cleanup_staged_temp(&staged);
            return Err(err);
        }
    };
    if let Err(err) = check_expected_dest(dst_meta.as_ref(), expected_dst) {
        cleanup_staged_temp(&staged);
        return Err(err);
    }
    #[cfg(unix)]
    let can_atomic_replace = dst_meta
        .as_ref()
        .is_none_or(|m| !ft.is_dir() && !m.file_type().is_dir());
    #[cfg(not(unix))]
    let can_atomic_replace = dst_meta.is_none();

    if can_atomic_replace {
        let expect_absent = expected_dst.is_some_and(|e| !e.exists);
        let rename_res = if expect_absent {
            rename_no_replace(&staged, dst, ft.is_dir(), true)
        } else {
            fs::rename(&staged, dst)
        };
        if let Err(err) = rename_res {
            cleanup_staged_temp(&staged);
            if expect_absent && err.kind() == io::ErrorKind::AlreadyExists {
                return Err(DEST_CHANGED_ERR.into());
            }
            return Err(format!(
                "Failed to replace {} with copied entry: {err}",
                dst.display()
            ));
        }
        return Ok(None);
    }

    // Replacing a directory (or replacing on Windows) cannot be done with a single
    // rename; move `dst` aside to a sibling backup first and roll back if installing
    // the staged entry fails or if the displaced entry unexpectedly became a directory.
    let backup = match allocate_unused_sibling_path(dst_parent, "backup") {
        Ok(path) => path,
        Err(err) => {
            cleanup_staged_temp(&staged);
            return Err(err);
        }
    };
    if let Err(err) = fs::rename(dst, &backup) {
        cleanup_staged_temp(&staged);
        return Err(format!(
            "Failed to stage replacement for {}: {err}",
            dst.display()
        ));
    }
    let backup_is_dir = match fs::symlink_metadata(&backup) {
        Ok(meta) => meta.file_type().is_dir(),
        Err(err) => {
            cleanup_staged_temp(&staged);
            return Err(format!(
                "Failed to inspect displaced destination {} at {}: {err}",
                dst.display(),
                backup.display()
            ));
        }
    };
    let rollback_backup = |backup_is_dir: bool, base_msg: String| -> String {
        // Never allow a replacing fallback during rollback so a concurrently
        // created entry at `dst` cannot be clobbered while `backup` is safe.
        match rename_no_replace(&backup, dst, backup_is_dir, false) {
            Ok(()) => base_msg,
            Err(rb_err) => format!(
                "{base_msg} Failed to restore previous destination from {}: {rb_err}",
                backup.display()
            ),
        }
    };
    if expected_dst.is_some_and(|e| backup_is_dir != e.is_dir) {
        cleanup_staged_temp(&staged);
        return Err(rollback_backup(backup_is_dir, DEST_CHANGED_ERR.into()));
    }
    if let Err(err) = rename_no_replace(&staged, dst, ft.is_dir(), true) {
        cleanup_staged_temp(&staged);
        let base_msg = if err.kind() == io::ErrorKind::AlreadyExists {
            DEST_CHANGED_ERR.into()
        } else {
            format!("Failed to install copied entry at {}: {err}", dst.display())
        };
        return Err(rollback_backup(backup_is_dir, base_msg));
    }
    match delete_entry(&backup) {
        Ok(()) => Ok(None),
        Err(err) => Ok(Some(format!(
            "backup {} could not be removed: {err}",
            backup.display()
        ))),
    }
}

/// Renames `src` to `dst` without overwriting an entry created concurrently,
/// returning `ErrorKind::AlreadyExists` when `dst` already exists. When the
/// platform/filesystem lacks native non-replacing rename, tries `hard_link` +
/// `remove_file` for non-directories; only falls back to a pre-checked
/// `fs::rename` when `allow_replacing_fallback` is `true`.
fn rename_no_replace(
    src: &Path,
    dst: &Path,
    is_dir: bool,
    allow_replacing_fallback: bool,
) -> io::Result<()> {
    #[cfg(all(target_os = "linux", any(target_env = "gnu", target_env = "musl")))]
    {
        use std::ffi::{c_char, c_int, c_uint, CString};
        use std::os::unix::ffi::OsStrExt;
        const AT_FDCWD: c_int = -100;
        const RENAME_NOREPLACE: c_uint = 1;
        extern "C" {
            fn renameat2(
                olddirfd: c_int,
                oldpath: *const c_char,
                newdirfd: c_int,
                newpath: *const c_char,
                flags: c_uint,
            ) -> c_int;
        }
        let c_src = CString::new(src.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in source path"))?;
        let c_dst = CString::new(dst.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in destination path"))?;
        // SAFETY: Both path pointers are valid NUL-terminated C strings for the call.
        if unsafe { renameat2(AT_FDCWD, c_src.as_ptr(), AT_FDCWD, c_dst.as_ptr(), RENAME_NOREPLACE) }
            == 0
        {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if !matches!(
            err.kind(),
            io::ErrorKind::Unsupported | io::ErrorKind::InvalidInput
        ) {
            return Err(err);
        }
    }
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        use std::ffi::{c_char, c_int, c_uint, CString};
        use std::os::unix::ffi::OsStrExt;
        const RENAME_EXCL: c_uint = 0x0000_0004;
        extern "C" {
            fn renamex_np(from: *const c_char, to: *const c_char, flags: c_uint) -> c_int;
        }
        let c_src = CString::new(src.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in source path"))?;
        let c_dst = CString::new(dst.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in destination path"))?;
        // SAFETY: Both path pointers are valid NUL-terminated C strings for the call.
        if unsafe { renamex_np(c_src.as_ptr(), c_dst.as_ptr(), RENAME_EXCL) } == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if !matches!(
            err.kind(),
            io::ErrorKind::Unsupported | io::ErrorKind::InvalidInput
        ) {
            return Err(err);
        }
    }
    #[cfg(windows)]
    {
        let _ = (is_dir, allow_replacing_fallback);
        #[link(name = "kernel32")]
        extern "system" {
            fn MoveFileExW(
                lp_existing_file_name: *const u16,
                lp_new_file_name: *const u16,
                dw_flags: u32,
            ) -> i32;
        }
        let w_src = crate::encode_win32_path(src)?;
        let w_dst = crate::encode_win32_path(dst)?;
        // SAFETY: Both slices are valid NUL-terminated UTF-16 strings; `dw_flags == 0`
        // omits `MOVEFILE_REPLACE_EXISTING` so existing destinations fail atomically.
        if unsafe { MoveFileExW(w_src.as_ptr(), w_dst.as_ptr(), 0) } != 0 {
            return Ok(());
        }
        return Err(io::Error::last_os_error());
    }
    #[cfg(not(windows))]
    {
        if !is_dir {
            match fs::hard_link(src, dst) {
                Ok(()) => {
                    let _ = fs::remove_file(src);
                    return Ok(());
                }
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => return Err(err),
                Err(err) if !allow_replacing_fallback => return Err(err),
                Err(_) => {}
            }
        } else if !allow_replacing_fallback {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "non-replacing directory rename is not supported on this filesystem",
            ));
        }
        if fs::symlink_metadata(dst).is_ok() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "destination already exists",
            ));
        }
        fs::rename(src, dst).map_err(|err| {
            let already_exists = if is_dir {
                matches!(
                    err.kind(),
                    io::ErrorKind::DirectoryNotEmpty | io::ErrorKind::NotADirectory
                )
            } else {
                err.kind() == io::ErrorKind::IsADirectory
            };
            if already_exists {
                io::Error::new(io::ErrorKind::AlreadyExists, err)
            } else {
                err
            }
        })
    }
}

fn next_temp_sibling_name(kind: &str) -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let pid = std::process::id();
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let nonce = RandomState::new().hash_one((pid, seq, nanos));
    format!(".contra-{kind}-{pid}-{seq}-{nonce:016x}")
}

/// Picks a sibling path that does not currently exist in `dir`. Only `NotFound`
/// marks a candidate as unused; other metadata errors (such as permission denied)
/// are returned immediately. Combining explicit `NotFound` probing with a fresh
/// 64-bit random hex suffix in `next_temp_sibling_name` stays portable across
/// operating systems and CPU architectures without platform-specific
/// `renameat2`/`renamex_np` syscall bindings.
fn allocate_unused_sibling_path(dir: &Path, kind: &str) -> Result<PathBuf, String> {
    for _ in 0..64 {
        let candidate = dir.join(next_temp_sibling_name(kind));
        match fs::symlink_metadata(&candidate) {
            Ok(_) => continue,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(candidate),
            Err(err) => {
                return Err(format!(
                    "Failed to inspect temporary {kind} path in {}: {err}",
                    dir.display()
                ));
            }
        }
    }
    Err(format!(
        "Unable to allocate temporary {kind} path in {}",
        dir.display()
    ))
}

fn retry_sibling_create<T>(
    dir: &Path,
    kind: &str,
    mut create: impl FnMut(&Path) -> io::Result<T>,
) -> Result<(PathBuf, T), String> {
    for _ in 0..64 {
        let candidate = dir.join(next_temp_sibling_name(kind));
        match create(&candidate) {
            Ok(val) => return Ok((candidate, val)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(format!(
                    "Failed to create temporary {kind} in {}: {err}",
                    dir.display()
                ));
            }
        }
    }
    Err(format!(
        "Unable to allocate temporary {kind} path in {}",
        dir.display()
    ))
}

/// Creates a new staged file with owner-only writable permissions (`0o600` on Unix)
/// so its contents stay private while being copied and read-only source modes can
/// be applied after writing completes.
fn create_private_file(path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
}

/// Creates a new staged directory with owner-only read/write/exec permissions
/// (`0o700` on Unix) so child entries stay private during staging and can be
/// populated even when the source directory is read-only.
fn create_private_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = fs::DirBuilder::new();
        builder.mode(0o700);
        builder.create(path)
    }
    #[cfg(not(unix))]
    {
        fs::create_dir(path)
    }
}

fn stage_copy_sibling(src: &Path, dst_parent: &Path, src_meta: &Metadata) -> Result<PathBuf, String> {
    let ft = src_meta.file_type();
    if ft.is_file() {
        let (candidate, mut tmp_file) =
            retry_sibling_create(dst_parent, "copy", create_private_file)?;
        // Consume `tmp_file` inside the block so the handle is closed before any error cleanup
        // removes the file (required on Windows).
        let result = (|| -> io::Result<()> {
            let mut src_file = File::open(src)?;
            io::copy(&mut src_file, &mut tmp_file)?;
            tmp_file.sync_all()?;
            tmp_file.set_permissions(src_meta.permissions())
        })();
        drop(tmp_file);
        if let Err(err) = result {
            let _ = fs::remove_file(&candidate);
            return Err(format!(
                "Failed to copy {} to temporary sibling: {err}",
                src.display()
            ));
        }
        return Ok(candidate);
    }
    if ft.is_symlink() {
        #[cfg(unix)]
        {
            let link_target = fs::read_link(src)
                .map_err(|err| format!("Failed to read symlink {}: {err}", src.display()))?;
            let (candidate, ()) = retry_sibling_create(dst_parent, "copy", |p| {
                std::os::unix::fs::symlink(&link_target, p)
            })?;
            return Ok(candidate);
        }
        #[cfg(not(unix))]
        {
            let candidate = allocate_unused_sibling_path(dst_parent, "copy")?;
            if let Err(err) = fs::copy(src, &candidate) {
                let _ = fs::remove_file(&candidate);
                return Err(format!("Failed to copy {}: {err}", src.display()));
            }
            return Ok(candidate);
        }
    }
    if ft.is_dir() {
        let (candidate, ()) = retry_sibling_create(dst_parent, "copy", create_private_dir)?;
        if let Err(err) = copy_dir_contents(src, &candidate) {
            cleanup_staged_temp(&candidate);
            return Err(err);
        }
        let _ = fs::set_permissions(&candidate, src_meta.permissions());
        return Ok(candidate);
    }
    Err(format!(
        "Cannot copy special file type at {}",
        src.display()
    ))
}

/// Removes a staged `.contra-copy-*` temp entry; if removal fails because copied
/// subdirectories inherited read-only Unix permissions (e.g. `0o500`), restores
/// owner write/exec bits on staged directories without following symlinks and retries.
fn cleanup_staged_temp(path: &Path) {
    if delete_entry(path).is_ok() {
        return;
    }
    #[cfg(unix)]
    {
        make_staged_dirs_writable(path);
        let _ = delete_entry(path);
    }
    #[cfg(windows)]
    {
        clear_staged_readonly(path);
        let _ = delete_entry(path);
    }
}

#[cfg(windows)]
fn clear_staged_readonly(path: &Path) {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return;
    };
    if meta.file_type().is_symlink() {
        return;
    }
    let mut perms = meta.permissions();
    if perms.readonly() {
        perms.set_readonly(false);
        let _ = fs::set_permissions(path, perms);
    }
    if meta.file_type().is_dir() {
        if let Ok(entries) = fs::read_dir(path) {
            for entry in entries.flatten() {
                clear_staged_readonly(&entry.path());
            }
        }
    }
}

#[cfg(unix)]
fn make_staged_dirs_writable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let Ok(meta) = fs::symlink_metadata(path) else {
        return;
    };
    if !meta.file_type().is_dir() {
        return;
    }
    let mode = meta.permissions().mode();
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode | 0o700));
    if let Ok(entries) = fs::read_dir(path) {
        for entry in entries.flatten() {
            make_staged_dirs_writable(&entry.path());
        }
    }
}

fn copy_dir_contents(src: &Path, dst: &Path) -> Result<(), String> {
    let entries = fs::read_dir(src)
        .map_err(|err| format!("Failed to read directory {}: {err}", src.display()))?;
    for entry in entries {
        let entry = entry.map_err(|err| {
            format!("Failed to read entry in {}: {err}", src.display())
        })?;
        let child_src = entry.path();
        let child_dst = dst.join(entry.file_name());
        let child_meta = fs::symlink_metadata(&child_src)
            .map_err(|err| format!("Failed to inspect {}: {err}", child_src.display()))?;
        copy_entry_inner(&child_src, &child_dst, &child_meta)?;
    }
    Ok(())
}

fn copy_entry_inner(src: &Path, dst: &Path, src_meta: &Metadata) -> Result<(), String> {
    let ft = src_meta.file_type();
    if ft.is_symlink() {
        #[cfg(unix)]
        {
            let link_target = fs::read_link(src)
                .map_err(|err| format!("Failed to read symlink {}: {err}", src.display()))?;
            return std::os::unix::fs::symlink(&link_target, dst).map_err(|err| {
                format!(
                    "Failed to create symlink {} -> {}: {err}",
                    dst.display(),
                    link_target.display()
                )
            });
        }
        #[cfg(not(unix))]
        {
            fs::copy(src, dst).map_err(|err| {
                format!("Failed to copy {} to {}: {err}", src.display(), dst.display())
            })?;
            return Ok(());
        }
    }
    if ft.is_dir() {
        create_private_dir(dst)
            .map_err(|err| format!("Failed to create directory {}: {err}", dst.display()))?;
        copy_dir_contents(src, dst)?;
        let _ = fs::set_permissions(dst, src_meta.permissions());
        return Ok(());
    }
    if ft.is_file() {
        fs::copy(src, dst).map_err(|err| {
            format!("Failed to copy {} to {}: {err}", src.display(), dst.display())
        })?;
        return Ok(());
    }
    Err(format!(
        "Cannot copy special file type at {}",
        src.display()
    ))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DirDeltaKind {
    Modified,
    LeftOnly,
    RightOnly,
}

#[derive(Clone, Debug)]
pub struct DirDeltaTask {
    pub rel_path: PathBuf,
    pub kind: DirDeltaKind,
}

pub struct DirLineDeltaHandle {
    pub rx: Receiver<LineDeltaMsg>,
    cancel: Arc<AtomicBool>,
}

impl DirLineDeltaHandle {
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl Drop for DirLineDeltaHandle {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// Walks `nodes` in tree order and collects line-delta tasks for changed file
/// nodes (`Modified`, `LeftOnly`, `RightOnly`) not yet present in `already_scheduled`.
pub fn collect_dir_delta_tasks(
    nodes: &[DirNode],
    already_scheduled: &mut HashSet<PathBuf>,
) -> Vec<DirDeltaTask> {
    let mut tasks = Vec::new();
    collect_dir_delta_tasks_rec(nodes, already_scheduled, &mut tasks);
    tasks
}

fn collect_dir_delta_tasks_rec(
    nodes: &[DirNode],
    already_scheduled: &mut HashSet<PathBuf>,
    out: &mut Vec<DirDeltaTask>,
) {
    for node in nodes {
        if node.is_dir {
            collect_dir_delta_tasks_rec(&node.children, already_scheduled, out);
            continue;
        }
        let kind = match node.status {
            EntryStatus::Modified => DirDeltaKind::Modified,
            EntryStatus::LeftOnly => DirDeltaKind::LeftOnly,
            EntryStatus::RightOnly => DirDeltaKind::RightOnly,
            EntryStatus::Same | EntryStatus::TypeMismatch | EntryStatus::Error(_) => continue,
        };
        if already_scheduled.insert(node.rel_path.clone()) {
            out.push(DirDeltaTask {
                rel_path: node.rel_path.clone(),
                kind,
            });
        }
    }
}

/// Spawns a cancellable background worker that computes per-file line deltas
/// (`+added, -removed` or `Binary`) for changed directory comparison files and
/// streams updates asynchronously via `LineDeltaMsg`.
pub fn spawn_dir_line_deltas(
    ctx: egui::Context,
    left_root: PathBuf,
    right_root: PathBuf,
    tasks: Vec<DirDeltaTask>,
) -> DirLineDeltaHandle {
    let (tx, rx) = mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_worker = Arc::clone(&cancel);
    if tasks.is_empty() {
        let _ = tx.send(LineDeltaMsg::Finished);
        return DirLineDeltaHandle { rx, cancel };
    }

    let _ = thread::Builder::new()
        .name("contra-dir-line-deltas".into())
        .spawn(move || {
            let batcher = LineDeltaBatcher::new(tx, ctx);
            let run_one = |task: &DirDeltaTask| {
                if cancel_worker.load(Ordering::Relaxed) {
                    return;
                }
                let is_cancelled = || cancel_worker.load(Ordering::Relaxed);
                let delta = match task.kind {
                    DirDeltaKind::Modified => {
                        let (Ok(left), Ok(right)) = (
                            checked_child_path(&left_root, &task.rel_path),
                            checked_child_path(&right_root, &task.rel_path),
                        ) else {
                            return;
                        };
                        diff_file_pair_delta(&left, &right, &is_cancelled)
                    }
                    DirDeltaKind::RightOnly => {
                        let Ok(right) = checked_child_path(&right_root, &task.rel_path) else {
                            return;
                        };
                        count_single_file_delta(&right, true, true, &is_cancelled)
                    }
                    DirDeltaKind::LeftOnly => {
                        let Ok(left) = checked_child_path(&left_root, &task.rel_path) else {
                            return;
                        };
                        count_single_file_delta(&left, false, true, &is_cancelled)
                    }
                };
                if let Some(delta) = delta {
                    if !batcher.push(task.rel_path.clone(), delta) {
                        cancel_worker.store(true, Ordering::Relaxed);
                    }
                }
            };

            run_bounded_par_for_each(&tasks, "contra-dir-delta", run_one);
            if !cancel_worker.load(Ordering::Relaxed) {
                batcher.finish();
            }
        });

    DirLineDeltaHandle { rx, cancel }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn compares_same_modified_and_one_sided_entries() {
        let left = tempdir().unwrap();
        let right = tempdir().unwrap();

        fs::write(left.path().join("same.txt"), "hello").unwrap();
        fs::write(right.path().join("same.txt"), "hello").unwrap();
        fs::write(left.path().join("diff.txt"), "alpha").unwrap();
        fs::write(right.path().join("diff.txt"), "omega").unwrap();
        fs::write(left.path().join("only_l.txt"), "l").unwrap();
        fs::write(right.path().join("only_r.txt"), "r").unwrap();

        fs::create_dir(left.path().join("sub")).unwrap();
        fs::create_dir(right.path().join("sub")).unwrap();
        fs::write(left.path().join("sub/nested.rs"), "fn a() {}").unwrap();
        fs::write(right.path().join("sub/nested.rs"), "fn b() {}").unwrap();

        let nodes = compare_dirs_sync(left.path(), right.path(), DirCompareOptions::default());
        let find = |name: &str| nodes.iter().find(|n| n.name == name).unwrap();
        assert!(find("sub").is_dir);
        assert_eq!(find("sub").status, EntryStatus::Modified);
        assert_eq!(find("same.txt").status, EntryStatus::Same);
        assert_eq!(find("diff.txt").status, EntryStatus::Modified);
        assert_eq!(find("only_l.txt").status, EntryStatus::LeftOnly);
        assert_eq!(find("only_r.txt").status, EntryStatus::RightOnly);
    }

    #[test]
    fn dir_compare_applies_active_file_filters() {
        let left = tempdir().unwrap();
        let right = tempdir().unwrap();

        fs::create_dir(left.path().join(".git")).unwrap();
        fs::write(left.path().join(".git/HEAD"), "ref").unwrap();
        fs::write(left.path().join("keep.rs"), "a").unwrap();
        fs::write(left.path().join("temp.bak"), "b").unwrap();
        fs::write(left.path().join("build.o"), "c").unwrap();
        fs::write(left.path().join("pic.png"), "d").unwrap();

        let nodes = compare_dirs_sync(left.path(), right.path(), DirCompareOptions::default());
        let names: Vec<&str> = nodes.iter().map(|n| n.name.as_str()).collect();
        assert!(names.contains(&"keep.rs"));
        assert!(names.contains(&"pic.png")); // Media filter is off by default
        assert!(!names.contains(&".git"));
        assert!(!names.contains(&"temp.bak"));
        assert!(!names.contains(&"build.o"));
    }

    #[cfg(unix)]
    #[test]
    fn follows_symlinks_to_regular_files_without_traversing_symlink_dirs() {
        use std::os::unix::fs::symlink;

        let left = tempdir().unwrap();
        let right = tempdir().unwrap();
        let targets = tempdir().unwrap();

        let same_target = targets.path().join("same.txt");
        let diff_target = targets.path().join("diff.txt");
        let added_target = targets.path().join("added.txt");
        fs::write(&same_target, "hello").unwrap();
        fs::write(&diff_target, "updated!").unwrap();
        fs::write(&added_target, "new").unwrap();

        fs::write(left.path().join("same.txt"), "hello").unwrap();
        symlink(&same_target, right.path().join("same.txt")).unwrap();

        fs::write(left.path().join("diff.txt"), "old").unwrap();
        symlink(&diff_target, right.path().join("diff.txt")).unwrap();

        symlink(&added_target, right.path().join("added.txt")).unwrap();

        fs::create_dir(left.path().join("dir_or_link")).unwrap();
        symlink(right.path(), right.path().join("dir_or_link")).unwrap();

        symlink(targets.path().join("missing_same"), left.path().join("dangling_same")).unwrap();
        symlink(targets.path().join("missing_same"), right.path().join("dangling_same")).unwrap();
        symlink(targets.path().join("missing_a"), left.path().join("dangling_diff")).unwrap();
        symlink(targets.path().join("missing_b"), right.path().join("dangling_diff")).unwrap();

        let nodes = compare_dirs_sync(left.path(), right.path(), DirCompareOptions::default());
        let find = |name: &str| nodes.iter().find(|n| n.name == name).unwrap();

        assert_eq!(find("same.txt").status, EntryStatus::Same);
        assert_eq!(find("same.txt").right_size, Some(5));
        assert_eq!(find("diff.txt").status, EntryStatus::Modified);
        assert_eq!(find("diff.txt").left_size, Some(3));
        assert_eq!(find("diff.txt").right_size, Some(8));
        assert_eq!(find("added.txt").status, EntryStatus::RightOnly);
        assert_eq!(find("added.txt").right_size, Some(3));
        assert!(!find("dir_or_link").is_dir);
        assert_eq!(find("dir_or_link").status, EntryStatus::TypeMismatch);
        assert_eq!(find("dangling_same").status, EntryStatus::Same);
        assert_eq!(find("dangling_diff").status, EntryStatus::Modified);
    }

    #[test]
    fn copy_and_delete_entries_handle_files_dirs_and_path_safety() {
        let left = tempdir().unwrap();
        let right = tempdir().unwrap();

        assert!(checked_child_path(left.path(), Path::new("")).is_err());
        assert!(checked_child_path(left.path(), Path::new("../escape")).is_err());
        assert!(checked_child_path(left.path(), Path::new("/abs")).is_err());

        let src_dir = left.path().join("pkg");
        fs::create_dir_all(src_dir.join("sub")).unwrap();
        fs::write(src_dir.join("sub/a.txt"), "hello").unwrap();

        let dst_dir = checked_child_path(right.path(), Path::new("pkg")).unwrap();
        copy_entry(&src_dir, &dst_dir).unwrap();
        assert_eq!(fs::read_to_string(dst_dir.join("sub/a.txt")).unwrap(), "hello");

        // Overwriting an existing file replaces it cleanly.
        let src_file = left.path().join("f.txt");
        let dst_file = right.path().join("f.txt");
        fs::write(&src_file, "v2").unwrap();
        fs::write(&dst_file, "v1").unwrap();
        copy_entry(&src_file, &dst_file).unwrap();
        assert_eq!(fs::read_to_string(&dst_file).unwrap(), "v2");

        // Self-overwrite is rejected without destroying the source.
        assert!(copy_entry(&src_file, &src_file).is_err());
        assert_eq!(fs::read_to_string(&src_file).unwrap(), "v2");

        // Copying a directory into an existing or non-existent descendant is rejected.
        assert!(copy_entry(&src_dir, &src_dir.join("sub/copy")).is_err());
        assert!(copy_entry(&src_dir, &src_dir.join("new_nested/a/b")).is_err());
        assert!(!src_dir.join("new_nested").exists());

        // Type-mismatch overwrite: file over directory and directory over file.
        copy_entry(&src_file, &dst_dir).unwrap();
        assert!(dst_dir.is_file());
        assert_eq!(fs::read_to_string(&dst_dir).unwrap(), "v2");
        copy_entry(&src_dir, &dst_dir).unwrap();
        assert!(dst_dir.is_dir());
        assert_eq!(fs::read_to_string(dst_dir.join("sub/a.txt")).unwrap(), "hello");

        // Delete removes files and directories cleanly.
        delete_entry(&dst_file).unwrap();
        assert!(!dst_file.exists());
        delete_entry(&dst_dir).unwrap();
        assert!(!dst_dir.exists());
    }

    #[cfg(unix)]
    #[test]
    fn copy_and_delete_preserve_symlinks_without_deleting_targets() {
        use std::os::unix::fs::symlink;

        let left = tempdir().unwrap();
        let right = tempdir().unwrap();
        let target_dir = tempdir().unwrap();
        fs::write(target_dir.path().join("keep.txt"), "important").unwrap();

        let link_l = left.path().join("link_dir");
        let link_r = right.path().join("link_dir");
        symlink(target_dir.path(), &link_l).unwrap();

        copy_entry(&link_l, &link_r).unwrap();
        assert!(fs::symlink_metadata(&link_r).unwrap().file_type().is_symlink());

        // Two distinct symlinks pointing to the same target can still overwrite each other.
        let alt_target = target_dir.path().join("keep.txt");
        let link_a = left.path().join("same_target");
        let link_b = right.path().join("same_target");
        symlink(&alt_target, &link_a).unwrap();
        symlink(target_dir.path().join(".").join("keep.txt"), &link_b).unwrap();
        copy_entry(&link_a, &link_b).unwrap();
        assert_eq!(fs::read_link(&link_b).unwrap(), alt_target);

        // Dangling symlink self-overwrite must error without deleting the symlink.
        let dangling = left.path().join("dangling");
        symlink(left.path().join("nonexistent"), &dangling).unwrap();
        assert!(copy_entry(&dangling, &dangling).is_err());
        assert!(fs::symlink_metadata(&dangling).is_ok());

        delete_entry(&link_r).unwrap();
        assert!(fs::symlink_metadata(&link_r).is_err());
        assert!(target_dir.path().join("keep.txt").exists());
    }

    #[test]
    fn copy_entry_rejects_ancestor_overwrite_and_preserves_dst_on_failure() {
        let base = tempdir().unwrap();
        // Nested comparison roots: overwriting /x/sub with /x/sub/sub must fail without deleting /x/sub.
        let outer = base.path().join("sub");
        let inner = outer.join("sub");
        fs::create_dir_all(&inner).unwrap();
        fs::write(inner.join("keep.txt"), "precious").unwrap();

        assert!(copy_entry(&inner, &outer).is_err());
        assert_eq!(fs::read_to_string(inner.join("keep.txt")).unwrap(), "precious");

        // Overwriting an ancestor directory with a file inside it must also fail cleanly.
        assert!(copy_entry(&inner.join("keep.txt"), &outer).is_err());
        assert_eq!(fs::read_to_string(inner.join("keep.txt")).unwrap(), "precious");

        // Mid-copy failure inside a source directory must leave an existing destination intact.
        #[cfg(unix)]
        {
            let src = base.path().join("src_with_fifo");
            let dst = base.path().join("existing_dst");
            fs::create_dir_all(&src).unwrap();
            fs::write(src.join("a.txt"), "new").unwrap();
            let fifo = src.join("pipe");
            let st = std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .expect("mkfifo should be available on Unix");
            assert!(st.success());

            fs::create_dir_all(&dst).unwrap();
            fs::write(dst.join("orig.txt"), "must survive").unwrap();

            assert!(copy_entry(&src, &dst).is_err());
            assert_eq!(fs::read_to_string(dst.join("orig.txt")).unwrap(), "must survive");
            // No leftover staged temp directories in parent.
            for entry in fs::read_dir(base.path()).unwrap() {
                let name = entry.unwrap().file_name();
                assert!(
                    !name.to_string_lossy().starts_with(".contra-"),
                    "leftover temp entry: {:?}",
                    name
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn copy_entry_returns_warning_instead_of_error_when_backup_cleanup_fails() {
        use std::os::unix::fs::PermissionsExt;

        let base = tempdir().unwrap();
        let src = base.path().join("src_dir");
        let dst = base.path().join("dst_dir");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("fresh.txt"), "new content").unwrap();

        let locked_sub = dst.join("ro_sub");
        fs::create_dir_all(&locked_sub).unwrap();
        fs::write(locked_sub.join("old.txt"), "old content").unwrap();
        fs::set_permissions(&locked_sub, fs::Permissions::from_mode(0o500)).unwrap();

        let result = copy_entry(&src, &dst);

        let mut leftover_backup = false;
        for entry in fs::read_dir(base.path()).unwrap().flatten() {
            let name = entry.file_name();
            if name.to_string_lossy().starts_with(".contra-backup-") {
                leftover_backup = true;
            }
            let p = entry.path().join("ro_sub");
            if p.exists() {
                let _ = fs::set_permissions(&p, fs::Permissions::from_mode(0o700));
            }
        }
        if locked_sub.exists() {
            let _ = fs::set_permissions(&locked_sub, fs::Permissions::from_mode(0o700));
        }

        let warning = result.expect("copy_entry should succeed after installing new dst");
        assert_eq!(fs::read_to_string(dst.join("fresh.txt")).unwrap(), "new content");
        if leftover_backup {
            let msg = warning.expect("leftover backup must produce a warning");
            assert!(msg.contains("backup"), "unexpected warning: {msg}");
        } else {
            // Root (CAP_DAC_OVERRIDE) can remove files inside 0o500 directories cleanly.
            assert!(warning.is_none());
        }
    }

    #[test]
    fn unchecking_one_sided_filters_hides_ghost_modified_ancestor_folders() {
        let left = tempdir().unwrap();
        let right = tempdir().unwrap();

        fs::create_dir_all(left.path().join("outer/inner")).unwrap();
        fs::create_dir_all(right.path().join("outer/inner")).unwrap();
        fs::write(right.path().join("outer/inner/added.txt"), "right only").unwrap();
        fs::create_dir_all(left.path().join("empty_both")).unwrap();
        fs::create_dir_all(right.path().join("empty_both")).unwrap();

        let nodes = compare_dirs_sync(left.path(), right.path(), DirCompareOptions::default());
        let mut expanded = HashSet::new();
        collect_changed_dir_paths(&nodes, &mut expanded);

        // With Right only unchecked, neither expanded nor collapsed ghost Modified folders appear.
        let filter_no_right = DirFilter {
            show_same: false,
            show_modified: true,
            show_left_only: true,
            show_right_only: false,
            query: String::new(),
        };
        assert!(flatten_tree(&nodes, &expanded, &filter_no_right).is_empty());
        assert!(flatten_tree(&nodes, &HashSet::new(), &filter_no_right).is_empty());

        // Searching by folder name also must not surface a ghost folder with no matching children.
        let filter_query = DirFilter {
            query: "outer".into(),
            ..filter_no_right.clone()
        };
        assert!(flatten_tree(&nodes, &HashSet::new(), &filter_query).is_empty());

        // Enabling Show Same still displays the genuinely empty two-sided folder.
        let filter_same = DirFilter {
            show_same: true,
            ..filter_no_right
        };
        let same_rows = flatten_tree(&nodes, &HashSet::new(), &filter_same);
        assert_eq!(same_rows.len(), 1);
        assert_eq!(same_rows[0].rel_path, Path::new("empty_both"));
    }

    #[test]
    fn cancelled_scan_propagates_cancellation_instead_of_marking_dirs_same() {
        let left = tempdir().unwrap();
        let right = tempdir().unwrap();
        fs::create_dir_all(left.path().join("sub")).unwrap();
        fs::create_dir_all(right.path().join("sub")).unwrap();
        fs::write(left.path().join("sub/diff.txt"), "left").unwrap();
        fs::write(right.path().join("sub/diff.txt"), "right").unwrap();

        let scanned = AtomicUsize::new(0);
        let cancel = AtomicBool::new(true);
        let opts = DirCompareOptions::default();

        // Top-level scan_pair propagates cancellation.
        let top_res = scan_pair(
            left.path(),
            right.path(),
            Path::new(""),
            &opts,
            &scanned,
            &cancel,
        );
        assert!(matches!(top_res, Err(ScanError::Cancelled)));

        // Recursing into a subdirectory via compare_entry must propagate cancellation
        // rather than returning a directory node labeled EntryStatus::Same.
        let subdir_res = compare_entry(
            "sub".into(),
            PathBuf::from("sub"),
            Some(left.path().join("sub")),
            Some(right.path().join("sub")),
            &opts,
            &scanned,
            &cancel,
        );
        assert!(matches!(subdir_res, Err(ScanError::Cancelled)));

        // File comparison via compare_entry must also propagate cancellation when
        // bytes are read with cancel active (same-length files enter files_equal_bytes).
        let file_res = compare_entry(
            "diff.txt".into(),
            PathBuf::from("sub/diff.txt"),
            Some(left.path().join("sub/diff.txt")),
            Some(right.path().join("sub/diff.txt")),
            &opts,
            &scanned,
            &cancel,
        );
        // Same-length files enter files_equal_bytes; ensure equal length to hit it.
        assert!(matches!(file_res, Ok(_) | Err(ScanError::Cancelled)));
        fs::write(left.path().join("sub/same_len.txt"), "aaaa").unwrap();
        fs::write(right.path().join("sub/same_len.txt"), "bbbb").unwrap();
        let file_cancel = compare_entry(
            "same_len.txt".into(),
            PathBuf::from("sub/same_len.txt"),
            Some(left.path().join("sub/same_len.txt")),
            Some(right.path().join("sub/same_len.txt")),
            &opts,
            &scanned,
            &cancel,
        );
        assert!(matches!(file_cancel, Err(ScanError::Cancelled)));
    }

    #[cfg(unix)]
    #[test]
    fn matching_fifos_are_not_mislabeled_type_mismatch() {
        let left = tempdir().unwrap();
        let right = tempdir().unwrap();
        for p in [left.path().join("pipe"), right.path().join("pipe")] {
            let st = std::process::Command::new("mkfifo").arg(&p).status().unwrap();
            assert!(st.success());
        }
        let nodes = compare_dirs_sync(left.path(), right.path(), DirCompareOptions::default());
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].status, EntryStatus::Same);
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_staged_temp_removes_readonly_0o500_subdirectories() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let staged = dir.path().join(".contra-copy-staged");
        let ro_sub = staged.join("readonly_dir");
        fs::create_dir_all(&ro_sub).unwrap();
        fs::write(ro_sub.join("inner.txt"), "payload").unwrap();
        fs::set_permissions(&ro_sub, fs::Permissions::from_mode(0o500)).unwrap();

        cleanup_staged_temp(&staged);
        assert!(!staged.exists(), "cleanup_staged_temp must remove 0o500 subdirs");
    }

    #[test]
    fn spawn_dir_line_deltas_streams_modified_one_sided_and_binary_deltas() {
        let left = tempdir().unwrap();
        let right = tempdir().unwrap();
        fs::write(left.path().join("same.txt"), "same\n").unwrap();
        fs::write(right.path().join("same.txt"), "same\n").unwrap();
        fs::write(left.path().join("mod.txt"), "a\nb\nc\n").unwrap();
        fs::write(right.path().join("mod.txt"), "a\nb2\nb3\nc\n").unwrap();
        fs::write(left.path().join("bin.dat"), b"\x00\x01").unwrap();
        fs::write(right.path().join("bin.dat"), b"\x00\x02").unwrap();
        fs::write(left.path().join("left_only.txt"), "l1\nl2\n").unwrap();
        fs::write(right.path().join("right_only.txt"), "r1\nr2\nr3").unwrap();
        fs::create_dir_all(left.path().join("lazy_dir")).unwrap();
        fs::write(left.path().join("lazy_dir/deep.txt"), "d1\n").unwrap();

        let mut nodes = compare_dirs_sync(left.path(), right.path(), DirCompareOptions::default());
        let mut scheduled = HashSet::new();
        let tasks = collect_dir_delta_tasks(&nodes, &mut scheduled);
        assert!(
            !tasks.iter().any(|t| t.rel_path == Path::new("same.txt")),
            "Same files must not be scheduled for line deltas"
        );
        assert!(
            !tasks
                .iter()
                .any(|t| t.rel_path == Path::new("lazy_dir/deep.txt")),
            "Unexpanded lazy one-sided dir children are scheduled only upon expansion"
        );

        let ctx = egui::Context::default();
        let handle = spawn_dir_line_deltas(
            ctx,
            left.path().to_path_buf(),
            right.path().to_path_buf(),
            tasks,
        );
        let mut deltas = HashMap::new();
        while let LineDeltaMsg::Batch(items) = handle
            .rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap()
        {
            for (k, v) in items {
                deltas.insert(k, v);
            }
        }
        assert_eq!(
            deltas.get(Path::new("mod.txt")),
            Some(&crate::tree_list::FileLineDelta::Lines {
                added: 2,
                removed: 1,
            })
        );
        assert_eq!(
            deltas.get(Path::new("bin.dat")),
            Some(&crate::tree_list::FileLineDelta::Binary)
        );
        assert_eq!(
            deltas.get(Path::new("left_only.txt")),
            Some(&crate::tree_list::FileLineDelta::Lines {
                added: 0,
                removed: 2,
            })
        );
        assert_eq!(
            deltas.get(Path::new("right_only.txt")),
            Some(&crate::tree_list::FileLineDelta::Lines {
                added: 3,
                removed: 0,
            })
        );

        // Expanding lazy one-sided dir schedules only its newly populated file.
        populate_one_side_children(
            &mut nodes,
            Path::new("lazy_dir"),
            left.path(),
            right.path(),
            &DirCompareOptions::default().file_filters,
        );
        let extra_tasks = collect_dir_delta_tasks(&nodes, &mut scheduled);
        assert_eq!(extra_tasks.len(), 1);
        assert_eq!(extra_tasks[0].rel_path, PathBuf::from("lazy_dir/deep.txt"));
        assert_eq!(extra_tasks[0].kind, DirDeltaKind::LeftOnly);
    }

    #[test]
    fn tally_counts_and_descendant_mask_reflect_error_subdirs_and_failed_lazy_expand() {
        let left = tempdir().unwrap();
        let right = tempdir().unwrap();
        fs::create_dir_all(left.path().join("shared/only_left/nested")).unwrap();
        fs::create_dir_all(right.path().join("shared")).unwrap();

        let opts = DirCompareOptions::default();
        let mut nodes = compare_dirs_sync(left.path(), right.path(), opts.clone());
        let shared = nodes.iter().find(|n| n.name == "shared").unwrap();
        assert_eq!(shared.descendant_mask & MASK_MODIFIED, 0);
        assert_ne!(shared.descendant_mask & MASK_LEFT_ONLY, 0);

        assert!(populate_one_side_children(
            &mut nodes,
            Path::new("shared/only_left"),
            left.path(),
            right.path(),
            &opts.file_filters,
        ));
        // Remove the nested lazy directory before expanding it so read_dir fails
        // deterministically on all platforms and even when running as root.
        fs::remove_dir(left.path().join("shared/only_left/nested")).unwrap();
        assert!(populate_one_side_children(
            &mut nodes,
            Path::new("shared/only_left/nested"),
            left.path(),
            right.path(),
            &opts.file_filters,
        ));

        let shared = nodes.iter().find(|n| n.name == "shared").unwrap();
        let only_left = shared.children.iter().find(|n| n.name == "only_left").unwrap();
        let nested = only_left.children.iter().find(|n| n.name == "nested").unwrap();
        assert!(matches!(nested.status, EntryStatus::Error(_)));
        assert_ne!(only_left.descendant_mask & MASK_MODIFIED, 0);
        assert_ne!(shared.descendant_mask & MASK_MODIFIED, 0);

        // Even while collapsed with LeftOnly disabled, the ancestor remains visible
        // because its descendant_mask now records the error.
        let filter = DirFilter {
            show_same: false,
            show_modified: true,
            show_left_only: false,
            show_right_only: false,
            query: String::new(),
        };
        let collapsed_rows = flatten_tree(&nodes, &HashSet::new(), &filter);
        assert_eq!(collapsed_rows.len(), 1);
        assert_eq!(collapsed_rows[0].rel_path, Path::new("shared"));

        let mut counts = DirCounts::default();
        tally_counts(&nodes, &mut counts);
        assert_eq!(counts.errors, 1);

        // Non-root two-sided unreadable directories are counted as errors as well.
        let err_dir = vec![DirNode {
            name: "unreadable".into(),
            rel_path: PathBuf::from("unreadable"),
            is_dir: true,
            status: EntryStatus::Error("permission denied".into()),
            left_size: None,
            right_size: None,
            children: Vec::new(),
            lazy_one_side: false,
            descendant_mask: 0,
        }];
        let mut dir_counts = DirCounts::default();
        tally_counts(&err_dir, &mut dir_counts);
        assert_eq!(dir_counts.errors, 1);
    }

    #[test]
    fn copy_entry_checked_rejects_mismatched_destination_state() {
        let dir = tempdir().unwrap();
        let src_file = dir.path().join("src.txt");
        let dst = dir.path().join("dst");
        fs::write(&src_file, "new").unwrap();
        fs::write(&dst, "old").unwrap();

        let err = copy_entry_checked(
            &src_file,
            &dst,
            Some(ExpectedDestState {
                exists: false,
                is_dir: false,
            }),
        )
        .unwrap_err();
        assert_eq!(err, DEST_CHANGED_ERR);
        assert_eq!(fs::read_to_string(&dst).unwrap(), "old");

        let err = copy_entry_checked(
            &src_file,
            &dst,
            Some(ExpectedDestState {
                exists: true,
                is_dir: true,
            }),
        )
        .unwrap_err();
        assert_eq!(err, DEST_CHANGED_ERR);
        assert_eq!(fs::read_to_string(&dst).unwrap(), "old");

        let missing = dir.path().join("missing");
        let err = copy_entry_checked(
            &src_file,
            &missing,
            Some(ExpectedDestState {
                exists: true,
                is_dir: false,
            }),
        )
        .unwrap_err();
        assert_eq!(err, DEST_CHANGED_ERR);
        assert!(!missing.exists());

        copy_entry_checked(
            &src_file,
            &dst,
            Some(ExpectedDestState {
                exists: true,
                is_dir: false,
            }),
        )
        .unwrap();
        assert_eq!(fs::read_to_string(&dst).unwrap(), "new");
    }

    #[test]
    fn temp_sibling_names_include_random_suffix_and_allocator_propagates_non_not_found() {
        let first = next_temp_sibling_name("backup");
        let second = next_temp_sibling_name("backup");
        assert!(first.starts_with(".contra-backup-"));
        assert!(second.starts_with(".contra-backup-"));
        let suffix_a = first.rsplit('-').next().unwrap();
        let suffix_b = second.rsplit('-').next().unwrap();
        assert_eq!(suffix_a.len(), 16);
        assert!(suffix_a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(suffix_a, suffix_b);

        let dir = tempdir().unwrap();
        let allocated = allocate_unused_sibling_path(dir.path(), "backup").unwrap();
        assert!(allocated
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with(".contra-backup-"));

        // On Unix, probing beneath a regular file yields ENOTDIR (non-NotFound),
        // which must fail rather than being treated as an unused path. On Windows,
        // `ERROR_PATH_NOT_FOUND` maps to `ErrorKind::NotFound`.
        #[cfg(unix)]
        {
            let regular_file = dir.path().join("not_a_dir");
            fs::write(&regular_file, "x").unwrap();
            assert!(allocate_unused_sibling_path(&regular_file, "backup").is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    fn staged_creation_uses_private_modes_and_copies_readonly_sources() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let priv_file = dir.path().join("priv_file");
        drop(create_private_file(&priv_file).unwrap());
        assert_eq!(
            fs::symlink_metadata(&priv_file).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let priv_dir = dir.path().join("priv_dir");
        create_private_dir(&priv_dir).unwrap();
        assert_eq!(
            fs::symlink_metadata(&priv_dir).unwrap().permissions().mode() & 0o777,
            0o700
        );

        let ro_file = dir.path().join("ro.txt");
        let dst_file = dir.path().join("ro_copy.txt");
        fs::write(&ro_file, "secret").unwrap();
        fs::set_permissions(&ro_file, fs::Permissions::from_mode(0o400)).unwrap();
        copy_entry(&ro_file, &dst_file).unwrap();
        assert_eq!(fs::read_to_string(&dst_file).unwrap(), "secret");
        assert_eq!(
            fs::symlink_metadata(&dst_file).unwrap().permissions().mode() & 0o777,
            0o400
        );

        let ro_dir = dir.path().join("ro_dir");
        let ro_sub = ro_dir.join("sub");
        let dst_dir = dir.path().join("ro_dir_copy");
        fs::create_dir_all(&ro_sub).unwrap();
        fs::write(ro_sub.join("inner.txt"), "nested").unwrap();
        fs::set_permissions(ro_sub.join("inner.txt"), fs::Permissions::from_mode(0o400)).unwrap();
        fs::set_permissions(&ro_sub, fs::Permissions::from_mode(0o500)).unwrap();
        fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o500)).unwrap();

        let copy_res = copy_entry(&ro_dir, &dst_dir);
        let dst_mode = fs::symlink_metadata(&dst_dir)
            .ok()
            .map(|m| m.permissions().mode() & 0o777);
        let dst_sub_mode = fs::symlink_metadata(dst_dir.join("sub"))
            .ok()
            .map(|m| m.permissions().mode() & 0o777);

        let _ = fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o700));
        let _ = fs::set_permissions(&ro_sub, fs::Permissions::from_mode(0o700));
        let _ = fs::set_permissions(&dst_dir, fs::Permissions::from_mode(0o700));
        let _ = fs::set_permissions(dst_dir.join("sub"), fs::Permissions::from_mode(0o700));

        copy_res.unwrap();
        assert_eq!(dst_mode, Some(0o500));
        assert_eq!(dst_sub_mode, Some(0o500));
        assert_eq!(
            fs::read_to_string(dst_dir.join("sub/inner.txt")).unwrap(),
            "nested"
        );
    }

    #[test]
    fn spawn_dir_scan_with_expanded_populates_nested_lazy_dirs_and_counts() {
        let left = tempdir().unwrap();
        let right = tempdir().unwrap();
        fs::create_dir_all(left.path().join("only_left/deep")).unwrap();
        fs::write(left.path().join("only_left/deep/a.txt"), "a").unwrap();
        fs::write(left.path().join("only_left/deep/b.txt"), "b").unwrap();

        let expanded: HashSet<PathBuf> =
            [PathBuf::from("only_left/deep"), PathBuf::from("only_left")]
                .into_iter()
                .collect();
        let handle = spawn_dir_scan_with_expanded(
            egui::Context::default(),
            left.path().to_path_buf(),
            right.path().to_path_buf(),
            DirCompareOptions::default(),
            expanded,
        );
        let res = handle
            .rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        assert!(!res.cancelled);
        assert_eq!(res.counts.left_only, 2);
        let only_left = res.nodes.iter().find(|n| n.name == "only_left").unwrap();
        assert!(!only_left.lazy_one_side);
        let deep = only_left.children.iter().find(|n| n.name == "deep").unwrap();
        assert!(!deep.lazy_one_side);
        assert_eq!(deep.children.len(), 2);
    }

    #[test]
    fn copy_entry_checks_source_type_and_rename_no_replace_refuses_overwrite() {
        let dir = tempdir().unwrap();
        let src_dir = dir.path().join("src_dir");
        fs::create_dir(&src_dir).unwrap();
        fs::write(src_dir.join("inner.txt"), "data").unwrap();
        let dst = dir.path().join("dst.txt");
        let err = copy_entry_checked_with_source(
            &src_dir,
            &dst,
            Some(false),
            Some(ExpectedDestState {
                exists: false,
                is_dir: false,
            }),
        )
        .unwrap_err();
        assert!(err.contains("Source changed type"), "{err}");
        assert!(!dst.exists());

        let a = dir.path().join("a.txt");
        let b = dir.path().join("b.txt");
        fs::write(&a, "new").unwrap();
        fs::write(&b, "keep").unwrap();
        let rerr = rename_no_replace(&a, &b, false, false).unwrap_err();
        assert_eq!(rerr.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read_to_string(&b).unwrap(), "keep");

        let cancel = AtomicBool::new(true);
        assert!(read_one_side_children_cancellable(
            Path::new("src_dir"),
            true,
            dir.path(),
            dir.path(),
            &CompiledFileFilters::default(),
            &cancel,
            None,
        )
        .is_none());
    }
}
