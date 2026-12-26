use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

use super::GitSide;

const AUTO_EXPAND_LIMIT: usize = 200;

const MASK_MODIFIED: u8 = 1 << 0;
const MASK_ADDED: u8 = 1 << 1;
const MASK_DELETED: u8 = 1 << 2;
const MASK_CONFLICTED: u8 = 1 << 3;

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
        crate::join_git_rel_path(&self.repo_root, &self.rel_path)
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

/// Returns `true` when `row` is an untracked file entry, used to distinguish
/// egui widget IDs and line deltas when a staged deletion (`D  foo`) and an
/// untracked file (`?? foo`) share the same `tree_path`.
pub fn row_is_untracked(row: &FlatGitRow) -> bool {
    !row.is_dir && row.kind == GitStatusKind::Untracked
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
        if !node.is_dir {
            // `finalize_git_tree` sorts all directory nodes ahead of file nodes.
            break;
        }
        if node.tree_path == dir_path {
            return Some(node);
        }
        if dir_path.starts_with(&node.tree_path) {
            if let Some(found) = find_dir_node(&node.children, dir_path) {
                return Some(found);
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

