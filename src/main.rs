mod app;
mod context_menu;
mod crash_log;
mod detach;
mod diff_engine;
mod diff_view;
mod dir_diff;
mod dir_view;
mod dpi;
mod editor_pane;
mod external_editor;
mod filters;
mod fonts;
mod git_log;
mod git_log_view;
mod git_vcs;
mod icon;
mod markdown_view;
mod move_detect;
mod repo_top;
mod repo_view;
mod self_update;
mod settings;
mod settings_view;
mod shared_buf;
mod status_ui;
mod syntax;
mod text_buf;
mod theme;
mod tree_list;
mod vcs_view;

use std::ffi::{OsStr, OsString};
use std::path::{Component, Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};

use clap::Parser;
use eframe::egui;

use crate::app::{ContraApp, LaunchTarget, StartupPrefetch};
use crate::git_vcs::GitDiffCliSpec;
use crate::settings::{Settings, MIN_WINDOW_SIZE};

/// Allows a background worker started before `eframe::run_native()` to wake the
/// UI as soon as the `egui::Context` becomes available.
#[derive(Clone, Default)]
pub struct RepaintNotifier {
    state: Arc<Mutex<RepaintNotifierState>>,
}

#[derive(Default)]
struct RepaintNotifierState {
    ctx: Option<egui::Context>,
    pending: bool,
}

impl RepaintNotifier {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_ctx(ctx: egui::Context) -> Self {
        Self {
            state: Arc::new(Mutex::new(RepaintNotifierState {
                ctx: Some(ctx),
                pending: false,
            })),
        }
    }

    pub fn attach(&self, ctx: egui::Context) {
        let should_repaint = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.ctx = Some(ctx.clone());
            std::mem::take(&mut guard.pending)
        };
        if should_repaint {
            ctx.request_repaint();
        }
    }

    pub fn request_repaint(&self) {
        let ctx = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            match &guard.ctx {
                Some(ctx) => Some(ctx.clone()),
                None => {
                    guard.pending = true;
                    None
                }
            }
        };
        if let Some(ctx) = ctx {
            ctx.request_repaint();
        }
    }
}

pub fn path_display_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

/// Joins a Git-reported relative path (which uses `/` separators on all OSes)
/// onto `root`, converting separators to `\` on Windows so paths joined onto a
/// verbatim `\\?\` root remain accepted by Win32 and `std::fs`.
pub(crate) fn join_git_rel_path(root: &Path, rel: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let mut out = root.to_path_buf();
        for comp in rel.components() {
            if !matches!(comp, Component::CurDir) {
                out.push(comp.as_os_str());
            }
        }
        out
    }
    #[cfg(not(windows))]
    {
        root.join(rel)
    }
}

/// Encodes a Windows path as a NUL-terminated UTF-16 buffer for raw Win32 APIs,
/// rejecting embedded NULs, normalizing `/` inside verbatim `\\?\` paths, and
/// resolving relative paths before applying a `\\?\` (or `\\?\UNC\`) prefix when
/// the resolved path reaches Win32's 248-unit long-path threshold.
#[cfg(windows)]
pub(crate) fn encode_win32_path(path: &Path) -> std::io::Result<Vec<u16>> {
    use std::os::windows::ffi::OsStrExt;
    use std::path::Prefix;

    let raw_wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    if raw_wide.contains(&0) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "NUL in Windows path",
        ));
    }
    let to_backslash = |u: u16| if u == b'/' as u16 { b'\\' as u16 } else { u };
    let is_verbatim = |p: Prefix<'_>| {
        matches!(
            p,
            Prefix::Verbatim(_) | Prefix::VerbatimUNC(_, _) | Prefix::VerbatimDisk(_)
        )
    };
    if matches!(path.components().next(), Some(Component::Prefix(p)) if is_verbatim(p.kind())) {
        return Ok(raw_wide.into_iter().map(to_backslash).chain(Some(0)).collect());
    }

    let resolved = if path.is_relative() {
        std::path::absolute(path)?
    } else {
        path.to_path_buf()
    };
    let resolved_wide: Vec<u16> = resolved.as_os_str().encode_wide().collect();
    if resolved_wide.contains(&0) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "NUL in Windows path",
        ));
    }
    if matches!(resolved.components().next(), Some(Component::Prefix(p)) if is_verbatim(p.kind())) {
        return Ok(resolved_wide
            .into_iter()
            .map(to_backslash)
            .chain(Some(0))
            .collect());
    }

    // Match Rust std's `get_long_path` 248-unit threshold (covers both directory
    // APIs capped at 248 and file APIs capped at 260 including trailing NUL).
    const WIN32_LONG_PATH_THRESHOLD: usize = 248;
    let mut wide = resolved_wide;
    if wide.len() >= WIN32_LONG_PATH_THRESHOLD {
        let norm = normalize_path(&resolved, None);
        let mut comps = norm.components();
        let extended: Option<Vec<u16>> = match (comps.next(), comps.next()) {
            (Some(Component::Prefix(p)), _) if matches!(p.kind(), Prefix::UNC(_, _)) => {
                let raw: Vec<u16> = norm.as_os_str().encode_wide().map(to_backslash).collect();
                raw.strip_prefix(&[b'\\' as u16, b'\\' as u16]).map(|rest| {
                    "\\\\?\\UNC\\"
                        .encode_utf16()
                        .chain(rest.iter().copied())
                        .collect()
                })
            }
            (Some(Component::Prefix(p)), Some(Component::RootDir))
                if matches!(p.kind(), Prefix::Disk(_)) =>
            {
                Some(
                    "\\\\?\\"
                        .encode_utf16()
                        .chain(norm.as_os_str().encode_wide().map(to_backslash))
                        .collect(),
                )
            }
            _ => None,
        };
        if let Some(ext) = extended {
            if !ext.contains(&0) {
                wide = ext;
            }
        }
    }
    wide.push(0);
    Ok(wide)
}

/// Lexically resolves `path` against `cwd` (when relative) and collapses `.` / `..`
/// components without requiring the path to exist on disk or dereferencing symlinks.
pub fn normalize_path(path: &Path, cwd: Option<&Path>) -> PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else if let Some(base) = cwd {
        base.join(path)
    } else {
        path.to_path_buf()
    };
    let mut parts: Vec<Component<'_>> = Vec::new();
    for comp in joined.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => match parts.last() {
                Some(Component::Normal(_)) => {
                    parts.pop();
                }
                Some(Component::RootDir) => {}
                _ => parts.push(comp),
            },
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => {
                parts.push(comp);
            }
        }
    }
    if parts.is_empty() {
        PathBuf::from(".")
    } else {
        parts.iter().collect()
    }
}

/// Returns `true` for keys that can produce a companion `Event::Text` on key press.
fn key_can_emit_text(key: egui::Key) -> bool {
    use egui::Key::*;
    matches!(
        key,
        Space
            | Colon
            | Comma
            | Backslash
            | Slash
            | Pipe
            | Questionmark
            | Exclamationmark
            | OpenBracket
            | CloseBracket
            | OpenCurlyBracket
            | CloseCurlyBracket
            | Backtick
            | Minus
            | Period
            | Plus
            | Equals
            | Semicolon
            | Quote
            | Num0
            | Num1
            | Num2
            | Num3
            | Num4
            | Num5
            | Num6
            | Num7
            | Num8
            | Num9
            | A
            | B
            | C
            | D
            | E
            | F
            | G
            | H
            | I
            | J
            | K
            | L
            | M
            | N
            | O
            | P
            | Q
            | R
            | S
            | T
            | U
            | V
            | W
            | X
            | Y
            | Z
    )
}

/// Returns `true` when an immediately following short `Event::Text` should be
/// dropped along with a consumed key press. `Ctrl`/`Cmd` shortcuts do not emit
/// companion text in `egui-winit`, so a trailing keyless `Event::Text` is kept.
fn should_drop_companion_text(pattern: egui::Modifiers, key: egui::Key) -> bool {
    key_can_emit_text(key) && !(pattern.ctrl || pattern.command || pattern.mac_cmd)
}

fn is_companion_text(event: &egui::Event) -> bool {
    matches!(event, egui::Event::Text(text) if text.chars().count() <= 2)
}

/// Consumes all matching key-press events for the first entry in `bindings`
/// whose modifiers match `pattern` exactly (unlike `InputState::consume_key`,
/// which ignores extra Shift/Alt), coalescing duplicate presses of that binding
/// within a single frame so repeated presses (such as `Alt+<key>`) cannot leak.
/// For printable keys without `Ctrl`/`Cmd`, also consumes the immediately
/// following companion `Event::Text` (emitted by `egui-winit` on `Alt+<key>`)
/// so consumed shortcuts cannot leak characters into focused inputs or editors.
pub fn consume_exact_binding<T: Copy>(
    input: &mut egui::InputState,
    bindings: &[(egui::Modifiers, egui::Key, T)],
) -> Option<T> {
    for &(pattern, key, action) in bindings {
        let mut matched = false;
        let mut drop_companion_text = false;
        input.events.retain(|event| {
            if drop_companion_text {
                drop_companion_text = false;
                if is_companion_text(event) {
                    return false;
                }
            }
            let hit = matches!(
                event,
                egui::Event::Key {
                    key: ev_key,
                    modifiers: ev_mods,
                    pressed: true,
                    ..
                } if *ev_key == key && ev_mods.matches_exact(pattern)
            );
            if hit {
                matched = true;
                drop_companion_text = should_drop_companion_text(pattern, key);
            }
            !hit
        });
        if matched {
            return Some(action);
        }
    }
    None
}

/// Consumes every key-press event matching an entry in `bindings` with exact
/// modifiers and returns the corresponding actions in event order. Intended for
/// repeat-sensitive shortcuts (such as zooming or stepping tabs) that should not
/// coalesce multiple presses in a single frame. Applies the same companion
/// `Event::Text` drop guard as [`consume_exact_binding`] per match.
pub fn drain_exact_bindings<T: Copy>(
    input: &mut egui::InputState,
    bindings: &[(egui::Modifiers, egui::Key, T)],
) -> Vec<T> {
    let mut actions = Vec::new();
    let mut drop_companion_text = false;
    input.events.retain(|event| {
        if drop_companion_text {
            drop_companion_text = false;
            if is_companion_text(event) {
                return false;
            }
        }
        if let egui::Event::Key {
            key: ev_key,
            modifiers: ev_mods,
            pressed: true,
            ..
        } = *event
        {
            if let Some(&(pattern, key, action)) = bindings
                .iter()
                .find(|&&(pattern, key, _)| ev_key == key && ev_mods.matches_exact(pattern))
            {
                actions.push(action);
                drop_companion_text = should_drop_companion_text(pattern, key);
                return false;
            }
        }
        true
    });
    actions
}

/// Consumes a bare `Escape` key press (no modifiers) from `input`.
pub fn escape_shortcut_pressed(input: &mut egui::InputState) -> bool {
    const ESC: &[(egui::Modifiers, egui::Key, ())] = &[(egui::Modifiers::NONE, egui::Key::Escape, ())];
    consume_exact_binding(input, ESC).is_some()
}

/// Returns `Some(1)` for `Ctrl+Tab` (next tab) and `Some(-1)` for
/// `Shift+Ctrl+Tab` (previous tab), rejecting `Alt`, macOS `Cmd`, and
/// unmodified `Tab`/`Shift+Tab`.
pub(crate) fn ctrl_tab_step_delta(modifiers: egui::Modifiers) -> Option<isize> {
    if modifiers.alt || modifiers.mac_cmd || !(modifiers.ctrl || modifiers.command) {
        return None;
    }
    Some(if modifiers.shift { -1 } else { 1 })
}

/// Removes `Ctrl+Tab` / `Shift+Ctrl+Tab` key-press events from `events` and
/// returns their cumulative signed tab-step delta.
pub(crate) fn drain_ctrl_tab_delta(events: &mut Vec<egui::Event>) -> isize {
    let mut delta = 0isize;
    events.retain(|event| {
        if let egui::Event::Key {
            key: egui::Key::Tab,
            pressed: true,
            modifiers,
            ..
        } = *event
        {
            if let Some(step) = ctrl_tab_step_delta(modifiers) {
                delta = delta.saturating_add(step);
                return false;
            }
        }
        true
    });
    delta
}

/// Consumes a bare `F10` key press (no modifiers) to open or toggle a context menu.
pub fn context_menu_shortcut_pressed(input: &mut egui::InputState) -> bool {
    const F10: &[(egui::Modifiers, egui::Key, ())] = &[(egui::Modifiers::NONE, egui::Key::F10, ())];
    consume_exact_binding(input, F10).is_some()
}

/// Returns `true` and consumes the event when Meld's refresh shortcut (`Ctrl+R` / `F5`) is pressed.
pub fn refresh_shortcut_pressed(ui: &egui::Ui) -> bool {
    const BINDINGS: &[(egui::Modifiers, egui::Key, ())] = &[
        (egui::Modifiers::COMMAND, egui::Key::R, ()),
        (egui::Modifiers::NONE, egui::Key::F5, ()),
    ];
    ui.is_enabled() && ui.input_mut(|i| consume_exact_binding(i, BINDINGS).is_some())
}

/// Returns `true` and consumes the event when the Find / Filter shortcut (`Ctrl+F`) is pressed.
pub fn find_shortcut_pressed(ui: &egui::Ui) -> bool {
    const BINDINGS: &[(egui::Modifiers, egui::Key, ())] =
        &[(egui::Modifiers::COMMAND, egui::Key::F, ())];
    ui.is_enabled() && ui.input_mut(|i| consume_exact_binding(i, BINDINGS).is_some())
}

/// Keeps the top visible row anchored when a virtualized list's row stride changes.
pub fn rescale_list_scroll(
    scroll_y: &mut f32,
    last_row_stride: &mut Option<f32>,
    row_stride: f32,
    item_spacing_y: f32,
    row_count: usize,
    viewport_h: f32,
) -> Option<f32> {
    let prev = last_row_stride.replace(row_stride)?;
    if (row_stride - prev).abs() <= 0.01 || prev <= 0.0 || *scroll_y <= 0.0 {
        return None;
    }
    let top_row = *scroll_y / prev;
    let total_h = (row_count as f32 * row_stride - item_spacing_y).max(0.0);
    let max_scroll = (total_h - viewport_h).max(0.0);
    let next_y = (top_row * row_stride).clamp(0.0, max_scroll);
    *scroll_y = next_y;
    Some(next_y)
}

/// Applies vertical keyboard navigation (`Up`/`Down`/`PageUp`/`PageDown`/`Home`/`End`)
/// to a single-select list while its filter input is unfocused, returning the
/// target scroll offset whenever the resulting selection lies outside the viewport.
pub fn handle_list_keyboard_nav(
    ui: &egui::Ui,
    filter_focused: bool,
    selected: &mut Option<usize>,
    len: usize,
    scroll_y: f32,
    viewport_h: f32,
    row_stride: f32,
) -> Option<f32> {
    if len == 0 || filter_focused || !ui.is_enabled() {
        return None;
    }
    let page = (viewport_h / row_stride).floor().max(1.0) as usize;
    let last = len - 1;
    let next = ui.input(|i| {
        i.events.iter().find_map(|event| {
            let egui::Event::Key {
                key,
                pressed: true,
                modifiers,
                ..
            } = *event
            else {
                return None;
            };
            if modifiers.ctrl || modifiers.command || modifiers.alt || modifiers.shift {
                return None;
            }
            match key {
                egui::Key::ArrowDown => Some(selected.map_or(0, |cur| (cur + 1).min(last))),
                egui::Key::ArrowUp => Some(selected.map_or(last, |cur| cur.saturating_sub(1))),
                egui::Key::PageDown => {
                    Some(selected.map_or(page.min(last), |cur| (cur + page).min(last)))
                }
                egui::Key::PageUp => Some(selected.map_or(0, |cur| cur.saturating_sub(page))),
                egui::Key::Home => Some(0),
                egui::Key::End => Some(last),
                _ => None,
            }
        })
    })?;
    *selected = Some(next);
    scroll_row_into_view(next, scroll_y, viewport_h, row_stride)
}

/// Minimum height of a list pane that sits above a resizable bottom panel, measured from the
/// top of the pane to the splitter.
const MIN_LIST_PANE_HEIGHT: f32 = 32.0;

/// Returns the tallest a bottom preview panel may be while leaving `MIN_LIST_PANE_HEIGHT` for
/// the list above it. Call this right before showing the panel, while `ui` still has the
/// height of both panes available.
///
/// In a very short window this can be less than the preview's own minimum height, because the
/// list is the primary content.
pub fn max_preview_panel_height(ui: &egui::Ui) -> f32 {
    (ui.available_height() - MIN_LIST_PANE_HEIGHT)
        .clamp(0.0, settings::MAX_GIT_LOG_PREVIEW_HEIGHT)
}

/// Frame for a list that sits directly above a resizable bottom panel.
///
/// The panel's splitter can be grabbed within `resize_grab_radius_side` of its line, but egui
/// gives the pointer to whichever widget was added last, so list rows and the horizontal
/// scroll bar would take over any part of that area they overlap. The bottom margin ends the
/// list where the grab area begins.
pub fn list_above_splitter_frame(ui: &egui::Ui, fill: egui::Color32) -> egui::Frame {
    let grab_radius = ui.style().interaction.resize_grab_radius_side;
    egui::Frame::NONE.fill(fill).inner_margin(egui::Margin {
        bottom: grab_radius.ceil() as i8,
        ..egui::Margin::ZERO
    })
}

/// Reserves the two-row toolbar/header strip and separator used by list views
/// while custom startup fonts are still loading so the lower panel keeps its
/// vertical position without drawing text.
pub fn reserve_list_loading_header(ui: &mut egui::Ui) {
    let row_w = ui.available_width();
    ui.allocate_space(egui::vec2(row_w, ui.spacing().interact_size.y));
    ui.allocate_space(egui::vec2(
        row_w,
        ui.text_style_height(&egui::TextStyle::Small),
    ));
    ui.separator();
}

/// Returns the target vertical scroll offset needed to bring row `index` into
/// view, or `None` when it is already fully visible.
pub fn scroll_row_into_view(
    index: usize,
    scroll_y: f32,
    viewport_h: f32,
    row_stride: f32,
) -> Option<f32> {
    let top = index as f32 * row_stride;
    let bottom = top + row_stride;
    if top < scroll_y {
        Some(top)
    } else if bottom > scroll_y + viewport_h {
        Some((bottom - viewport_h).max(0.0))
    } else {
        None
    }
}

#[derive(Parser, Debug)]
#[command(
    name = "contra",
    version = self_update::cli_version(),
    about = "Visual diff and merge tool"
)]
struct Cli {
    /// Custom pane label (repeatable, matched positionally to input paths).
    #[arg(short = 'L', long = "label", value_name = "LABEL", allow_hyphen_values = true)]
    labels: Vec<String>,

    /// Target file path when saving the merged result (middle pane for 3-way, right pane for 2-way).
    #[arg(short = 'o', long = "output", value_name = "OUTFILE")]
    output: Option<PathBuf>,

    /// Open a native Git diff view (remaining arguments are passed to `git diff`).
    #[arg(long = "git-diff")]
    git_diff: bool,

    /// With `--git-diff`, also include untracked files when comparing against the working tree.
    #[arg(long = "include-untracked")]
    include_untracked: bool,

    /// With `--git-diff`, compare HEAD vs. working tree across the main repo and all initialized submodules.
    #[arg(long = "all-submodules")]
    all_submodules: bool,

    /// With `--git-diff`, disable Git rename detection (`--no-renames`).
    #[arg(long = "no-rename-detection")]
    no_rename_detection: bool,

    /// With `--git-diff`, run Git inside `<DIR>` instead of the current working directory (`-C` must appear before `--git-diff`).
    #[arg(short = 'C', long = "git-repo", value_name = "DIR")]
    git_repo: Option<PathBuf>,

    /// Open an Android `repo` workspace overview (uses `--repo-top`, `$ANDROID_BUILD_TOP`, or walks up from cwd to find `.repo/`).
    #[arg(long = "repo")]
    repo: bool,

    /// Android `repo` workspace directory (implies `--repo`).
    #[arg(long = "repo-top", value_name = "DIR")]
    repo_top: Option<PathBuf>,

    /// Open a Markdown file in the standalone rendered Markdown viewer tab.
    #[arg(long = "markdown", alias = "md")]
    markdown: bool,

    /// Stay attached to the terminal until the window closes (default detaches after startup).
    #[arg(long = "wait")]
    wait: bool,

    /// Update `contra` to the latest version using `cargo install`.
    #[arg(long = "update", exclusive = true)]
    update: bool,

    /// Check whether a newer version of `contra` is available.
    #[arg(long = "check-update", exclusive = true)]
    check_update: bool,

    /// Zero paths (Git log or Android repo in cwd, else launcher), 1 dir (Git log or Android repo), 1 file (Git diff vs. HEAD, or Markdown viewer for `.md` outside Git), 2 files/folders, or 3 files.
    #[arg(value_name = "PATH")]
    paths: Vec<PathBuf>,
}

/// Returns `true` when `arg` is a `contra` option that consumes the following CLI token.
fn contra_opt_consumes_next(arg: &OsStr, before_git_diff: bool) -> bool {
    arg == "-L"
        || arg == "--label"
        || arg == "-o"
        || arg == "--output"
        || arg == "--git-repo"
        || arg == "--repo-top"
        || (before_git_diff && arg == "-C")
}

/// Returns `true` when `arg` is any form of `-L`/`--label` or `-o`/`--output`.
fn is_file_diff_only_flag(arg: &OsStr) -> bool {
    arg == "-L"
        || arg == "--label"
        || arg == "-o"
        || arg == "--output"
        || strip_os_prefix(arg, "-L").is_some_and(|rest| !rest.is_empty())
        || strip_os_prefix(arg, "--label=").is_some()
        || strip_os_prefix(arg, "-o").is_some_and(|rest| !rest.is_empty())
        || strip_os_prefix(arg, "--output=").is_some()
}

/// Scans raw CLI tokens (stepping over option values so values like `-L --git-diff`
/// or `-S -V` are not mistaken for standalone flags) and reports whether `--git-diff`
/// was requested alongside any top-level help/version flag.
fn scan_cli_git_diff_and_help(args: &[OsString]) -> (bool, Option<&OsStr>) {
    let mut saw_git_diff = false;
    let mut help_or_version: Option<&OsStr> = None;
    let mut i = 1usize;
    while i < args.len() {
        let arg = args[i].as_os_str();
        if arg == "--" {
            break;
        }
        if arg == "-h" || arg == "--help" || arg == "-V" || arg == "--version" {
            help_or_version.get_or_insert(arg);
            i += 1;
            continue;
        }
        if arg == "--git-diff" {
            saw_git_diff = true;
            i += 1;
            continue;
        }
        if contra_opt_consumes_next(arg, !saw_git_diff)
            || crate::git_vcs::git_diff_arg_consumes_next(arg)
        {
            i += 2;
            continue;
        }
        i += 1;
    }
    (saw_git_diff, help_or_version)
}

/// Checks whether raw CLI arguments invoke `--git-diff` (without an unconsumed help/version flag).
fn is_git_diff_invocation(args: &[OsString]) -> bool {
    let (saw_git_diff, help_or_version) = scan_cli_git_diff_and_help(args);
    saw_git_diff && help_or_version.is_none()
}

fn strip_os_prefix(arg: &OsStr, prefix: &str) -> Option<OsString> {
    let rest = arg.as_encoded_bytes().strip_prefix(prefix.as_bytes())?;
    // SAFETY: `prefix` is valid UTF-8 (`&str`), so `rest` begins on a valid UTF-8 /
    // platform-encoded `OsStr` boundary within `arg.as_encoded_bytes()`.
    Some(unsafe { OsStr::from_encoded_bytes_unchecked(rest) }.to_os_string())
}

fn push_repo_dir(repo_dir: &mut Option<PathBuf>, dir: &OsStr) {
    let next = PathBuf::from(dir);
    *repo_dir = Some(match repo_dir.take() {
        Some(base) => base.join(next),
        None => next,
    });
}

struct ParsedGitDiffCli {
    spec: GitDiffCliSpec,
    wait: bool,
}

/// Parses `--git-diff` mode directly from raw OS arguments without spawning `git`
/// subprocesses, so hyphenated `git diff` flags pass through untouched and
/// repository/revision resolution can run in the background.
fn parse_git_diff_cli_args(args: &[OsString]) -> Result<ParsedGitDiffCli, String> {
    let mut include_untracked = false;
    let mut all_submodules = false;
    let mut no_rename_detection = false;
    let mut wait = false;
    let mut repo_dir: Option<PathBuf> = None;
    let mut raw_diff_args: Vec<OsString> = Vec::new();
    let mut saw_git_diff = false;

    let mut i = 1usize;
    while i < args.len() {
        let arg = &args[i];
        if arg == "--" {
            // Forward `--` and all trailing pathspecs directly to `git diff`.
            raw_diff_args.extend_from_slice(&args[i..]);
            break;
        }
        if is_file_diff_only_flag(arg) {
            return Err("-L/--label and -o/--output cannot be used with --git-diff.".into());
        }
        if arg == "--update" || arg == "--check-update" {
            return Err(format!(
                "{} cannot be used with --git-diff.",
                arg.to_string_lossy()
            ));
        }
        if arg == "--repo"
            || strip_os_prefix(arg, "--repo=").is_some()
            || arg == "--repo-top"
            || strip_os_prefix(arg, "--repo-top=").is_some()
        {
            return Err(
                "--repo and --repo-top cannot be used with --git-diff (use -C/--git-repo to specify the Git repository)."
                    .into(),
            );
        }
        if arg == "--markdown"
            || strip_os_prefix(arg, "--markdown=").is_some()
            || arg == "--md"
            || strip_os_prefix(arg, "--md=").is_some()
        {
            return Err("--markdown/--md cannot be used with --git-diff.".into());
        }
        if arg == "--git-diff" {
            saw_git_diff = true;
            i += 1;
            continue;
        }
        if arg == "--wait" {
            wait = true;
            i += 1;
            continue;
        }
        if arg == "--include-untracked" {
            include_untracked = true;
            i += 1;
            continue;
        }
        if arg == "--all-submodules" {
            all_submodules = true;
            i += 1;
            continue;
        }
        if arg == "--no-rename-detection" {
            no_rename_detection = true;
            i += 1;
            continue;
        }
        if arg == "--git-repo" || (!saw_git_diff && arg == "-C") {
            let Some(dir) = args
                .get(i + 1)
                .filter(|d| !d.is_empty() && *d != "--git-diff")
            else {
                return Err(format!(
                    "{} requires a non-empty directory argument.",
                    arg.to_string_lossy()
                ));
            };
            push_repo_dir(&mut repo_dir, dir);
            i += 2;
            continue;
        }
        if let Some(dir) = strip_os_prefix(arg, "--git-repo=") {
            if dir.is_empty() {
                return Err("--git-repo= requires a non-empty directory argument.".into());
            }
            push_repo_dir(&mut repo_dir, &dir);
            i += 1;
            continue;
        }
        if !saw_git_diff {
            if let Some(dir) = strip_os_prefix(arg, "-C") {
                if !dir.is_empty() {
                    push_repo_dir(&mut repo_dir, &dir);
                    i += 1;
                    continue;
                }
            }
        }
        raw_diff_args.push(arg.clone());
        if crate::git_vcs::git_diff_arg_consumes_next(arg) {
            if let Some(val) = args.get(i + 1) {
                raw_diff_args.push(val.clone());
                i += 2;
                continue;
            }
        }
        i += 1;
    }

    let work_dir = match repo_dir {
        Some(dir) => {
            if !dir.is_dir() {
                return Err(format!(
                    "Repository path is not an existing directory: {}",
                    dir.display()
                ));
            }
            dir
        }
        None => std::env::current_dir().map_err(|err| format!("Failed to determine cwd: {err}"))?,
    };
    let spec = GitDiffCliSpec::new(
        work_dir,
        raw_diff_args,
        include_untracked,
        all_submodules,
        no_rename_detection,
    )?;
    Ok(ParsedGitDiffCli { spec, wait })
}

#[cfg(test)]
fn parse_git_diff_cli_spec(args: &[OsString]) -> Result<GitDiffCliSpec, String> {
    parse_git_diff_cli_args(args).map(|parsed| parsed.spec)
}

#[cfg(test)]
fn parse_git_diff_cli(args: &[OsString]) -> Result<crate::git_vcs::GitDiffRequest, String> {
    parse_git_diff_cli_spec(args)?.resolve()
}

#[cfg(any(test, target_os = "linux"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LinuxBackend {
    Auto,
    X11,
    Wayland,
}

#[cfg(any(test, target_os = "linux"))]
fn is_wsl_kernel_release(osrelease: &str) -> bool {
    let lower = osrelease.to_ascii_lowercase();
    lower.contains("microsoft") || lower.contains("wsl")
}

/// Parses `CONTRA_ALT_DRAG` (`1` enables native Alt+Left move and Alt+Right
/// 3x3-grid resize).
fn parse_alt_drag_env(raw: Option<&OsStr>) -> bool {
    raw.and_then(OsStr::to_str)
        .is_some_and(|value| value.trim() == "1")
}

/// Parses an explicit `CONTRA_BACKEND` override (`x11`, `wayland`, or empty).
/// Returns `Err(())` for unrecognized non-empty values so callers can warn and fall back.
#[cfg(any(test, target_os = "linux"))]
fn parse_linux_backend_override(raw: &str) -> Result<Option<LinuxBackend>, ()> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        Ok(None)
    } else if trimmed.eq_ignore_ascii_case("x11") {
        Ok(Some(LinuxBackend::X11))
    } else if trimmed.eq_ignore_ascii_case("wayland") {
        Ok(Some(LinuxBackend::Wayland))
    } else {
        Err(())
    }
}

/// Parses a DRM GPU device node name into a sort key so `renderD<N>` nodes are
/// probed in ascending numeric order before `card<N>` nodes. Preferring `renderD`
/// first avoids briefly acquiring DRM master on `card<N>` and avoids waking a
/// sleeping secondary dGPU (`card1`/`renderD129`) on hybrid-graphics laptops.
#[cfg(any(test, target_os = "linux"))]
fn drm_device_sort_key(name: &str) -> Option<(u8, u32)> {
    if let Some(rest) = name.strip_prefix("renderD") {
        let num = rest.parse::<u32>().ok()?;
        return Some((0, num));
    }
    if let Some(rest) = name.strip_prefix("card") {
        let num = rest.parse::<u32>().ok()?;
        return Some((1, num));
    }
    None
}

/// Returns `true` when `target` names a software-only virtual DRM device or driver
/// (`vgem` or `vkms`, including numbered or configfs variants) that cannot provide
/// hardware 3D acceleration.
#[cfg(any(test, target_os = "linux"))]
fn is_virtual_drm_target(target: &Path) -> bool {
    let Some(name) = target.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    lower == "vgem"
        || lower == "vkms"
        || lower.starts_with("vgem.")
        || lower.starts_with("vgem-")
        || lower.starts_with("vkms.")
        || lower.starts_with("vkms-")
}

/// Inspects sysfs (`/sys/class/drm/<name>/{device,device/driver}`) to detect
/// software-only virtual DRM devices (`vgem`, `vkms`). Returns `false` when
/// sysfs metadata is absent (for example in minimal containers) so real GPUs
/// are not misclassified.
#[cfg(any(test, target_os = "linux"))]
fn is_virtual_drm_device(sys_drm_dir: &Path, name: &str) -> bool {
    let dev_link = sys_drm_dir.join(name).join("device");
    if std::fs::read_link(&dev_link)
        .ok()
        .is_some_and(|target| is_virtual_drm_target(&target))
    {
        return true;
    }
    let driver_link = dev_link.join("driver");
    std::fs::read_link(&driver_link)
        .ok()
        .is_some_and(|target| is_virtual_drm_target(&target))
}

/// Returns `true` when `dri_dir` (normally `/dev/dri`) contains at least one
/// non-virtual DRM GPU device node (`renderD<N>` or `card<N>`) that the current
/// process can open for read/write (as Mesa requires for hardware DRM rendering).
/// On WSL2, `/dev/dri` only exposes `vgem`, so this intentionally returns `false`
/// (skipping noisy failing DRI2/Zink probes) unless the user opts into a driver
/// explicitly (e.g. `GALLIUM_DRIVER=d3d12`).
#[cfg(any(test, target_os = "linux"))]
fn dir_has_drm_gpu_device(dri_dir: &Path, sys_drm_dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(dri_dir) else {
        return false;
    };
    let mut candidates: Vec<((u8, u32), String, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let key = drm_device_sort_key(&name)?;
            Some((key, name, entry.path()))
        })
        .collect();
    candidates.sort_by_key(|(key, _, _)| *key);

    candidates.into_iter().any(|(_, name, path)| {
        !is_virtual_drm_device(sys_drm_dir, &name)
            && std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(path)
                .is_ok()
    })
}

#[cfg(target_os = "linux")]
fn has_drm_gpu_device() -> bool {
    dir_has_drm_gpu_device(Path::new("/dev/dri"), Path::new("/sys/class/drm"))
}

#[cfg(target_os = "linux")]
static FORCED_SOFTWARE_GL: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[cfg(any(test, target_os = "linux"))]
fn apply_gl_fallback_env_cleanup(cmd: &mut std::process::Command, forced_software_gl: bool) {
    if forced_software_gl {
        cmd.env_remove("LIBGL_ALWAYS_SOFTWARE");
    }
}

/// Removes `LIBGL_ALWAYS_SOFTWARE` from a child `Command` when `contra` itself
/// injected it for GPU-less Linux startup, so external editors, git hooks, and
/// helper tools do not inherit forced software rendering.
pub(crate) fn clear_inherited_gl_fallback(cmd: &mut std::process::Command) {
    #[cfg(target_os = "linux")]
    apply_gl_fallback_env_cleanup(
        cmd,
        FORCED_SOFTWARE_GL.load(std::sync::atomic::Ordering::Relaxed),
    );
    #[cfg(not(target_os = "linux"))]
    let _ = cmd;
}

/// Mesa/GL environment overrides that opt out of automatic `LIBGL_ALWAYS_SOFTWARE=1`.
#[cfg(any(test, target_os = "linux"))]
#[derive(Clone, Copy, Debug, Default)]
struct GlEnvOverrides {
    libgl_always_software: bool,
    gallium_driver: bool,
    mesa_loader_driver_override: bool,
}

/// Returns `true` when `contra` should force Mesa software rendering (`LIBGL_ALWAYS_SOFTWARE=1`)
/// to skip failing DRI2/Zink hardware probes while honoring explicit user driver overrides.
/// Evaluates `has_gpu` lazily so explicit GL overrides avoid probing `/dev/dri`.
#[cfg(any(test, target_os = "linux"))]
fn should_force_software_gl(overrides: GlEnvOverrides, has_gpu: impl FnOnce() -> bool) -> bool {
    !overrides.libgl_always_software
        && !overrides.gallium_driver
        && !overrides.mesa_loader_driver_override
        && !has_gpu()
}

/// Resolves the Linux display backend.
/// - `CONTRA_BACKEND=wayland|x11` always takes precedence.
/// - Otherwise defers to `winit`'s automatic selection (Wayland when available,
///   falling back to X11).
#[cfg(any(test, target_os = "linux"))]
fn resolve_linux_backend(override_backend: Option<LinuxBackend>) -> LinuxBackend {
    override_backend.unwrap_or(LinuxBackend::Auto)
}

/// Mirrors `winit` 0.30.13's Wayland availability check: accepts a non-empty,
/// valid UTF-8 `WAYLAND_DISPLAY` or `WAYLAND_SOCKET`.
#[cfg(any(test, target_os = "linux"))]
fn has_wayland_env_from(wayland_display: Option<&OsStr>, wayland_socket: Option<&OsStr>) -> bool {
    let is_non_empty_utf8 =
        |raw: Option<&OsStr>| raw.and_then(OsStr::to_str).is_some_and(|v| !v.is_empty());
    is_non_empty_utf8(wayland_display) || is_non_empty_utf8(wayland_socket)
}

#[cfg(target_os = "linux")]
fn has_wayland_env() -> bool {
    has_wayland_env_from(
        std::env::var_os("WAYLAND_DISPLAY").as_deref(),
        std::env::var_os("WAYLAND_SOCKET").as_deref(),
    )
}

#[cfg(target_os = "linux")]
fn has_non_empty_env(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|v| !v.is_empty())
}

#[cfg(target_os = "linux")]
fn is_running_in_wsl() -> bool {
    if has_non_empty_env("WSL_DISTRO_NAME") || has_non_empty_env("WSL_INTEROP") {
        return true;
    }
    std::fs::read_to_string("/proc/sys/kernel/osrelease")
        .map(|s| is_wsl_kernel_release(&s))
        .unwrap_or(false)
}

/// Returns `true` when `contra` should disable `winit`'s Wayland CSD frame and
/// draw its own titlebar and resize borders inside `egui`.
///
/// On WSLg's Weston 9 compositor (`pixman-renderer`), `winit`'s CSD frames
/// (`sctk-adwaita` / `FallbackFrame`) grow a single `wl_shm_pool` via
/// `SlotPool::resize` on redraws (focus change, hover, or window resize), which
/// moves the mapping via `mremap` and segfaults Weston in `libpixman-1.so`.
#[cfg(any(test, target_os = "linux"))]
fn should_use_custom_titlebar(
    is_wsl: bool,
    backend: LinuxBackend,
    has_wayland_display: bool,
) -> bool {
    is_wsl
        && match backend {
            LinuxBackend::Wayland => true,
            LinuxBackend::Auto => has_wayland_display,
            LinuxBackend::X11 => false,
        }
}

#[cfg(target_os = "linux")]
fn parse_linux_backend_env(warn_invalid: bool) -> Option<LinuxBackend> {
    let raw = std::env::var_os("CONTRA_BACKEND")?;
    match raw.to_str().map(parse_linux_backend_override) {
        Some(Ok(parsed)) => parsed,
        Some(Err(())) | None => {
            if warn_invalid {
                eprintln!(
                    "contra: ignoring unknown CONTRA_BACKEND={:?} (expected \"x11\" or \"wayland\")",
                    raw.to_string_lossy()
                );
            }
            None
        }
    }
}

#[cfg(target_os = "linux")]
fn select_linux_backend(warn_invalid: bool) -> LinuxBackend {
    let override_backend = parse_linux_backend_env(warn_invalid);
    resolve_linux_backend(override_backend)
}

#[cfg(target_os = "linux")]
fn build_event_loop_hook(backend: LinuxBackend) -> Option<eframe::EventLoopBuilderHook> {
    match backend {
        LinuxBackend::Auto => None,
        LinuxBackend::X11 => Some(Box::new(|builder| {
            use winit::platform::x11::EventLoopBuilderExtX11 as _;
            builder.with_x11();
        })),
        LinuxBackend::Wayland => Some(Box::new(|builder| {
            use winit::platform::wayland::EventLoopBuilderExtWayland as _;
            builder.with_wayland();
        })),
    }
}

#[cfg(not(target_os = "linux"))]
fn build_event_loop_hook() -> Option<eframe::EventLoopBuilderHook> {
    None
}

enum CliOutcome {
    Launch { target: LaunchTarget, wait: bool },
    Update,
    CheckUpdate,
    Exit(ExitCode),
    Error { code: u8, message: String },
}

fn parse_cli(raw_args: &[OsString], is_detached_child: bool) -> CliOutcome {
    let android_build_top = std::env::var_os("ANDROID_BUILD_TOP");
    let cwd = std::env::current_dir().ok();
    parse_cli_with_env(
        raw_args,
        is_detached_child,
        android_build_top.as_deref(),
        cwd.as_deref(),
    )
}

fn parse_cli_with_env(
    raw_args: &[OsString],
    is_detached_child: bool,
    android_build_top: Option<&OsStr>,
    cwd: Option<&Path>,
) -> CliOutcome {
    if is_git_diff_invocation(raw_args) {
        match parse_git_diff_cli_args(raw_args) {
            Ok(parsed) => CliOutcome::Launch {
                target: LaunchTarget::GitDiffDeferred(parsed.spec),
                wait: parsed.wait,
            },
            Err(message) => CliOutcome::Error { code: 2, message },
        }
    } else {
        if let (true, Some(help_or_ver)) = scan_cli_git_diff_and_help(raw_args) {
            let prog = raw_args
                .first()
                .map(OsString::as_os_str)
                .unwrap_or_else(|| OsStr::new("contra"));
            if let Err(err) = Cli::try_parse_from([prog, help_or_ver]) {
                let _ = err.print();
            }
            return CliOutcome::Exit(ExitCode::SUCCESS);
        }
        let cli = match Cli::try_parse_from(raw_args) {
            Ok(cli) => cli,
            Err(err) => {
                let code = err.exit_code().clamp(0, 255) as u8;
                if is_detached_child && code != 0 {
                    return CliOutcome::Error {
                        code,
                        message: err.to_string().trim().to_owned(),
                    };
                }
                let _ = err.print();
                return CliOutcome::Exit(ExitCode::from(code));
            }
        };
        if cli.update {
            return CliOutcome::Update;
        }
        if cli.check_update {
            return CliOutcome::CheckUpdate;
        }
        if cli.include_untracked
            || cli.all_submodules
            || cli.no_rename_detection
            || cli.git_repo.is_some()
        {
            return CliOutcome::Error {
                code: 2,
                message: "--include-untracked, --all-submodules, --no-rename-detection, and -C/--git-repo require --git-diff.".into(),
            };
        }
        if cli.repo || cli.repo_top.is_some() {
            if cli.markdown {
                return CliOutcome::Error {
                    code: 2,
                    message: "--markdown cannot be combined with --repo/--repo-top.".into(),
                };
            }
            if !cli.paths.is_empty() || !cli.labels.is_empty() || cli.output.is_some() {
                return CliOutcome::Error {
                    code: 2,
                    message: "--repo/--repo-top cannot be combined with positional paths, -L/--label, or -o/--output.".into(),
                };
            }
            return match repo_top::resolve_android_repo_top(
                cli.repo_top.as_deref(),
                android_build_top,
                cwd,
            ) {
                Ok(repo_top) => CliOutcome::Launch {
                    target: LaunchTarget::RepoTop { repo_top },
                    wait: cli.wait,
                },
                Err(message) => CliOutcome::Error { code: 2, message },
            };
        }
        if cli.markdown {
            if !cli.labels.is_empty() || cli.output.is_some() {
                return CliOutcome::Error {
                    code: 2,
                    message: "--markdown cannot be combined with -L/--label or -o/--output.".into(),
                };
            }
            if cli.paths.len() != 1 {
                return CliOutcome::Error {
                    code: 2,
                    message: "--markdown expects exactly 1 Markdown file path.".into(),
                };
            }
            let path = cli.paths.into_iter().next().unwrap();
            return match LaunchTarget::markdown_for_file(path) {
                Ok(target) => CliOutcome::Launch {
                    target,
                    wait: cli.wait,
                },
                Err(message) => CliOutcome::Error { code: 2, message },
            };
        }
        match LaunchTarget::from_cli_with_cwd(cli.paths, cli.labels, cli.output, cwd) {
            Ok(target) => CliOutcome::Launch {
                target,
                wait: cli.wait,
            },
            Err(message) => CliOutcome::Error { code: 2, message },
        }
    }
}

fn main() -> ExitCode {
    #[cfg(windows)]
    self_update::cleanup_stale_windows_exe_backups();

    let raw_args: Vec<OsString> = std::env::args_os().collect();
    // Must run before any background threads are spawned because these remove
    // internal handoff env vars on detached child startup.
    let detach_status = detach::take_ready_notifier();
    let is_detached_child = !matches!(detach_status, detach::DetachStatus::NotDetached);
    let mut detached_stderr_log = crash_log::DetachedStderrLog::take_from_env(is_detached_child);
    crash_log::install_panic_hook();
    let ready_notifier = match detach_status {
        detach::DetachStatus::NotDetached => None,
        detach::DetachStatus::Detached(notifier) => notifier,
    };

    let (target, wait) = match parse_cli(&raw_args, is_detached_child) {
        CliOutcome::Launch { target, wait } => (target, wait),
        CliOutcome::Update => return self_update::run_update(),
        CliOutcome::CheckUpdate => return self_update::run_check_update(),
        CliOutcome::Exit(code) => {
            if let Some(ref notifier) = ready_notifier {
                notifier.notify_ok();
            }
            if code == ExitCode::SUCCESS {
                detached_stderr_log.cleanup_on_clean_exit();
            } else {
                detached_stderr_log.cleanup_if_empty();
            }
            return code;
        }
        CliOutcome::Error { code, message } => {
            let delivered = ready_notifier
                .as_ref()
                .is_some_and(|notifier| notifier.notify_err(code, &message));
            if !delivered {
                eprintln!("contra: {message}");
            }
            detached_stderr_log.cleanup_if_empty();
            return ExitCode::from(code);
        }
    };

    if !wait && !is_detached_child && detach::SUPPORTED {
        #[cfg(target_os = "linux")]
        let _ = parse_linux_backend_env(true);
        return detach::spawn_detached_and_wait(&raw_args);
    }

    // Probe DRM devices and apply `LIBGL_ALWAYS_SOFTWARE` after CLI validation
    // (so `--help`/`--version` and invalid invocations never touch `/dev/dri`),
    // and strictly before `StartupPrefetch::start` spawns any background threads.
    #[cfg(target_os = "linux")]
    let (event_loop_builder, may_use_wayland, use_custom_titlebar, forced_software_gl) = {
        let forced_software_gl = should_force_software_gl(
            GlEnvOverrides {
                libgl_always_software: has_non_empty_env("LIBGL_ALWAYS_SOFTWARE"),
                gallium_driver: has_non_empty_env("GALLIUM_DRIVER"),
                mesa_loader_driver_override: has_non_empty_env("MESA_LOADER_DRIVER_OVERRIDE"),
            },
            has_drm_gpu_device,
        );
        if forced_software_gl {
            std::env::set_var("LIBGL_ALWAYS_SOFTWARE", "1");
            FORCED_SOFTWARE_GL.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        let is_wsl = is_running_in_wsl();
        let backend = select_linux_backend(!is_detached_child);
        let use_custom_titlebar =
            should_use_custom_titlebar(is_wsl, backend, has_wayland_env());
        (
            build_event_loop_hook(backend),
            backend != LinuxBackend::X11,
            use_custom_titlebar,
            forced_software_gl,
        )
    };
    #[cfg(not(target_os = "linux"))]
    let (event_loop_builder, may_use_wayland, use_custom_titlebar, forced_software_gl) =
        (build_event_loop_hook(), false, false, false);

    let alt_drag_enabled = parse_alt_drag_env(std::env::var_os("CONTRA_ALT_DRAG").as_deref());
    crash_log::record_runtime_flags(use_custom_titlebar, alt_drag_enabled, forced_software_gl);
    let loaded_settings = Settings::load();
    // Start background file/dir/git scans and Wayland DPI detection before
    // `eframe::run_native()` so they overlap with window and OpenGL setup.
    let mut prefetch = StartupPrefetch::start(&target, &loaded_settings.settings, may_use_wayland);
    let initial_title = target.window_title();
    let mut viewport = egui::ViewportBuilder::default()
        .with_app_id(icon::APP_ID)
        .with_title(initial_title)
        .with_inner_size(loaded_settings.settings.window_size)
        .with_min_inner_size(MIN_WINDOW_SIZE);
    if use_custom_titlebar {
        viewport = viewport.with_decorations(false);
    }
    if let Some(app_icon) = icon::window_icon() {
        viewport = viewport.with_icon(app_icon);
    }
    let options = eframe::NativeOptions {
        viewport,
        event_loop_builder,
        ..Default::default()
    };

    let creator_ready = ready_notifier.clone();
    match eframe::run_native(
        icon::APP_ID,
        options,
        Box::new(move |cc| {
            let prefetched_dpi = std::mem::take(&mut prefetch.dpi);
            let base_scale = dpi::detect_base_scale(cc, prefetched_dpi);
            let app = ContraApp::new_with_prefetch(
                &cc.egui_ctx,
                target,
                loaded_settings,
                base_scale,
                prefetch,
            )
            .with_custom_titlebar(use_custom_titlebar)
            .with_alt_drag(alt_drag_enabled);
            if let Some(notifier) = creator_ready {
                notifier.notify_ok();
            }
            Ok(Box::new(app))
        }),
    ) {
        Ok(()) => {
            detached_stderr_log.cleanup_on_clean_exit();
            ExitCode::SUCCESS
        }
        Err(err) => {
            let msg = format!("failed to start window: {err}");
            let delivered = ready_notifier
                .as_ref()
                .is_some_and(|notifier| notifier.notify_err(1, &msg));
            if !delivered {
                eprintln!("contra: {msg}");
            }
            detached_stderr_log.cleanup_if_empty();
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git_vcs::GitDiffMode;
    use std::process::Command;

    #[test]
    fn git_diff_cli_handles_flag_ordering_help_and_repo_validation() {
        let dir = tempfile::tempdir().unwrap();
        let st = Command::new("git")
            .env("LC_ALL", "C")
            .arg("-C")
            .arg(dir.path())
            .args(["init", "-q"])
            .status()
            .unwrap();
        assert!(st.success());

        // Help after `--git-diff` falls back to clap help instead of `git diff --help`.
        let help_args: Vec<OsString> = ["contra", "--git-diff", "--help"]
            .into_iter()
            .map(OsString::from)
            .collect();
        assert!(!is_git_diff_invocation(&help_args));

        // `-C <dir>` before `--git-diff` selects the repository directory, and `-w` before
        // `--git-diff` is forwarded into `raw_diff_args`.
        let args: Vec<OsString> = vec![
            "contra".into(),
            "-C".into(),
            dir.path().as_os_str().to_os_string(),
            "-w".into(),
            "--git-diff".into(),
            "--include-untracked".into(),
            "--".into(),
            "src/".into(),
        ];
        assert!(is_git_diff_invocation(&args));
        let req = parse_git_diff_cli(&args).unwrap();
        match req.mode {
            GitDiffMode::Diff {
                include_untracked,
                raw_diff_args,
                ..
            } => {
                assert!(include_untracked);
                assert_eq!(
                    raw_diff_args,
                    vec![OsString::from("-w"), OsString::from("--"), OsString::from("src/")]
                );
            }
            other => panic!("expected Diff mode, got {other:?}"),
        }

        // `--git-repo <dir>` after `--git-diff` selects the repository directory, while `-C`
        // and `-C50%` after `--git-diff` are forwarded to `git diff` for copy detection.
        let copy_args: Vec<OsString> = vec![
            "contra".into(),
            "--git-diff".into(),
            "--git-repo".into(),
            dir.path().as_os_str().to_os_string(),
            "-C".into(),
            "-C50%".into(),
            "--".into(),
            "src/".into(),
        ];
        assert!(is_git_diff_invocation(&copy_args));
        let copy_req = parse_git_diff_cli(&copy_args).unwrap();
        match copy_req.mode {
            GitDiffMode::Diff { raw_diff_args, .. } => {
                assert_eq!(
                    raw_diff_args,
                    vec![
                        OsString::from("-C"),
                        OsString::from("-C50%"),
                        OsString::from("--"),
                        OsString::from("src/"),
                    ]
                );
            }
            other => panic!("expected Diff mode, got {other:?}"),
        }

        // A leading `--` separates contra flags from `git diff` args (used by `git-meld` / `gg`
        // for commit ranges like `contra --git-diff -- HEAD^..HEAD`), while a second `--`
        // passes through to `git diff` as its pathspec delimiter.
        let run_git_in_dir = |git_args: &[&str]| {
            let status = Command::new("git")
                .env("LC_ALL", "C")
                .arg("-C")
                .arg(dir.path())
                .args(git_args)
                .status()
                .unwrap();
            assert!(status.success(), "git {git_args:?} failed");
        };
        run_git_in_dir(&["config", "user.email", "test@example.com"]);
        run_git_in_dir(&["config", "user.name", "Test"]);
        std::fs::write(dir.path().join("file.txt"), "v1\n").unwrap();
        run_git_in_dir(&["add", "file.txt"]);
        run_git_in_dir(&["commit", "-q", "-m", "c1"]);
        std::fs::write(dir.path().join("file.txt"), "v2\n").unwrap();
        run_git_in_dir(&["add", "file.txt"]);
        run_git_in_dir(&["commit", "-q", "-m", "c2"]);

        let commit_range_args: Vec<OsString> = vec![
            "contra".into(),
            "-C".into(),
            dir.path().as_os_str().to_os_string(),
            "--git-diff".into(),
            "HEAD^..HEAD".into(),
        ];
        assert!(is_git_diff_invocation(&commit_range_args));
        let commit_req = parse_git_diff_cli(&commit_range_args).unwrap();
        assert_eq!(commit_req.left.label(), "HEAD^");
        assert_eq!(commit_req.right.label(), "HEAD");
        match &commit_req.mode {
            GitDiffMode::Diff { raw_diff_args, .. } => {
                assert_eq!(raw_diff_args, &vec![OsString::from("HEAD^..HEAD")]);
            }
            other => panic!("expected Diff mode, got {other:?}"),
        }
        let commit_entries = crate::git_vcs::run_git_scan(&commit_req).unwrap();
        assert_eq!(commit_entries.len(), 1);
        assert_eq!(commit_entries[0].rel_path, PathBuf::from("file.txt"));

        // A single `--` after `--git-diff` is preserved as Git's pathspec delimiter
        // so filenames colliding with branch names or starting with `-` disambiguate cleanly.
        let explicit_pathspec_args: Vec<OsString> = vec![
            "contra".into(),
            "-C".into(),
            dir.path().as_os_str().to_os_string(),
            "--git-diff".into(),
            "--".into(),
            "-dash.txt".into(),
        ];
        let explicit_req = parse_git_diff_cli(&explicit_pathspec_args).unwrap();
        match explicit_req.mode {
            GitDiffMode::Diff { raw_diff_args, .. } => {
                assert_eq!(
                    raw_diff_args,
                    vec![OsString::from("--"), OsString::from("-dash.txt")]
                );
            }
            other => panic!("expected Diff mode, got {other:?}"),
        }

        // Option arguments (`-L --git-diff`, `-o --git-diff`, `-S -V`, `-S --git-repo`) are
        // not mistaken for standalone flags, chained `-C` paths join in order, and
        // `-L`/`-o` are rejected in `--git-diff` mode.
        let label_named_git_diff: Vec<OsString> =
            ["contra", "-L", "--git-diff", "left.txt", "right.txt"]
                .into_iter()
                .map(OsString::from)
                .collect();
        assert!(!is_git_diff_invocation(&label_named_git_diff));
        let parsed_cli = Cli::try_parse_from(&label_named_git_diff)
            .expect("clap must accept hyphenated label values like --git-diff");
        assert_eq!(parsed_cli.labels, vec!["--git-diff".to_owned()]);

        let pickaxe_v: Vec<OsString> = ["contra", "--git-diff", "-S", "-V"]
            .into_iter()
            .map(OsString::from)
            .collect();
        assert!(is_git_diff_invocation(&pickaxe_v));

        let help_after_diff_flag: Vec<OsString> = ["contra", "--git-diff", "-w", "--help"]
            .into_iter()
            .map(OsString::from)
            .collect();
        assert_eq!(
            scan_cli_git_diff_and_help(&help_after_diff_flag),
            (true, Some(OsStr::new("--help")))
        );

        let pickaxe_repo_literal: Vec<OsString> = vec![
            "contra".into(),
            "-C".into(),
            dir.path().parent().unwrap().as_os_str().to_os_string(),
            "-C".into(),
            dir.path().file_name().unwrap().to_os_string(),
            "--git-diff".into(),
            "-S".into(),
            "--git-repo".into(),
        ];
        let pickaxe_req = parse_git_diff_cli(&pickaxe_repo_literal).unwrap();
        assert_eq!(
            pickaxe_req.repo_root,
            dir.path().canonicalize().unwrap()
        );
        match pickaxe_req.mode {
            GitDiffMode::Diff { raw_diff_args, .. } => {
                assert_eq!(
                    raw_diff_args,
                    vec![OsString::from("-S"), OsString::from("--git-repo")]
                );
            }
            other => panic!("expected Diff mode, got {other:?}"),
        }

        for rejected in [
            vec!["contra", "-L", "lbl", "--git-diff"],
            vec!["contra", "--git-diff", "-o", "out.txt"],
        ] {
            let v: Vec<OsString> = rejected.into_iter().map(OsString::from).collect();
            assert!(parse_git_diff_cli(&v).is_err());
        }

        // Empty `--git-repo=`, non-existent `-C`, and missing `-C` argument before `--git-diff`
        // fail at CLI parse time.
        let empty_repo: Vec<OsString> = ["contra", "--git-diff", "--git-repo="]
            .into_iter()
            .map(OsString::from)
            .collect();
        assert!(parse_git_diff_cli(&empty_repo).is_err());

        let missing_c_arg: Vec<OsString> = ["contra", "-C", "--git-diff"]
            .into_iter()
            .map(OsString::from)
            .collect();
        assert!(parse_git_diff_cli(&missing_c_arg).is_err());

        let bad_dir = dir.path().join("does_not_exist");
        let bad_repo: Vec<OsString> = vec![
            "contra".into(),
            "-C".into(),
            bad_dir.into_os_string(),
            "--git-diff".into(),
        ];
        assert!(parse_git_diff_cli(&bad_repo).is_err());
    }

    #[test]
    fn consume_exact_binding_drops_companion_text_without_eating_unrelated_text() {
        let key_press = |key: egui::Key, modifiers: egui::Modifiers| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        };

        // `Alt+X` emits both `Event::Key` and a companion `Event::Text("x")` in `egui-winit`;
        // consuming `Alt+X` drops both while preserving surrounding typed characters.
        let mut input = egui::InputState::default();
        input.events = vec![
            key_press(egui::Key::A, egui::Modifiers::NONE),
            egui::Event::Text("a".into()),
            key_press(egui::Key::X, egui::Modifiers::ALT),
            egui::Event::Text("x".into()),
            key_press(egui::Key::B, egui::Modifiers::NONE),
            egui::Event::Text("b".into()),
        ];
        let action = consume_exact_binding(
            &mut input,
            &[(egui::Modifiers::ALT, egui::Key::X, "maximize")],
        );
        assert_eq!(action, Some("maximize"));
        let remaining_text: Vec<&str> = input
            .events
            .iter()
            .filter_map(|e| match e {
                egui::Event::Text(s) => Some(s.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(remaining_text, vec!["a", "b"]);

        // Consuming a non-text key like `Escape` does not drop a following `Event::Text`.
        let mut esc_input = egui::InputState::default();
        esc_input.events = vec![
            key_press(egui::Key::Escape, egui::Modifiers::NONE),
            egui::Event::Text("z".into()),
        ];
        assert_eq!(
            consume_exact_binding(&mut esc_input, &[(egui::Modifiers::NONE, egui::Key::Escape, 1)]),
            Some(1)
        );
        assert!(esc_input
            .events
            .iter()
            .any(|e| matches!(e, egui::Event::Text(s) if s == "z")));

        // `Ctrl`/`Cmd` shortcuts preserve a trailing keyless `Event::Text`.
        for mods in [
            egui::Modifiers::CTRL,
            egui::Modifiers::COMMAND,
            egui::Modifiers::MAC_CMD,
        ] {
            let mut ctrl_input = egui::InputState::default();
            ctrl_input.events = vec![
                key_press(egui::Key::S, mods),
                egui::Event::Text("é".into()),
            ];
            assert_eq!(
                consume_exact_binding(&mut ctrl_input, &[(mods, egui::Key::S, "save")]),
                Some("save")
            );
            assert!(ctrl_input
                .events
                .iter()
                .any(|e| matches!(e, egui::Event::Text(s) if s == "é")));
        }
    }

    #[test]
    fn drain_exact_bindings_preserves_event_order_and_companion_text_guard() {
        let key_press = |key: egui::Key, modifiers: egui::Modifiers| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        };
        let mut input = egui::InputState::default();
        input.events = vec![
            key_press(egui::Key::Equals, egui::Modifiers::COMMAND),
            egui::Event::Text("=".into()),
            key_press(egui::Key::Equals, egui::Modifiers::COMMAND),
            key_press(egui::Key::Minus, egui::Modifiers::COMMAND),
            key_press(egui::Key::A, egui::Modifiers::ALT),
            egui::Event::Text("a".into()),
            key_press(egui::Key::Equals, egui::Modifiers::COMMAND),
            egui::Event::Text("keep".into()),
        ];
        let actions = drain_exact_bindings(
            &mut input,
            &[
                (egui::Modifiers::COMMAND, egui::Key::Equals, "in"),
                (egui::Modifiers::COMMAND, egui::Key::Minus, "out"),
                (egui::Modifiers::ALT, egui::Key::A, "alt_a"),
            ],
        );
        assert_eq!(actions, vec!["in", "in", "out", "alt_a", "in"]);
        let remaining_text: Vec<&str> = input
            .events
            .iter()
            .filter_map(|e| match e {
                egui::Event::Text(s) => Some(s.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(remaining_text, vec!["=", "keep"]);
    }

    #[test]
    fn has_wayland_env_mirrors_winit_check() {
        assert!(!has_wayland_env_from(None, None));
        assert!(!has_wayland_env_from(
            Some(OsStr::new("")),
            Some(OsStr::new(""))
        ));
        assert!(has_wayland_env_from(Some(OsStr::new("wayland-0")), None));
        assert!(has_wayland_env_from(None, Some(OsStr::new("3"))));
        assert!(has_wayland_env_from(
            Some(OsStr::new("")),
            Some(OsStr::new("3"))
        ));

        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt as _;
            let invalid = OsStr::from_bytes(b"wayland-\xff");
            assert!(!has_wayland_env_from(Some(invalid), None));
            assert!(!has_wayland_env_from(None, Some(invalid)));
            assert!(has_wayland_env_from(Some(invalid), Some(OsStr::new("3"))));
        }
    }

    #[test]
    fn linux_backend_defaults_to_auto_and_honors_override() {
        assert!(is_wsl_kernel_release("6.18.58.1-microsoft-standard-WSL2"));
        assert!(is_wsl_kernel_release("4.4.0-19041-Microsoft"));
        assert!(is_wsl_kernel_release("6.1.21.2-wsl2"));
        assert!(!is_wsl_kernel_release("6.8.0-45-generic"));
        assert!(!is_wsl_kernel_release("6.12.1-arch1-1"));

        // Override parser accepts x11/wayland case-insensitively, treats empty/whitespace
        // as unset, and rejects unknown values so callers can warn.
        assert_eq!(parse_linux_backend_override(""), Ok(None));
        assert_eq!(parse_linux_backend_override("   "), Ok(None));
        assert_eq!(
            parse_linux_backend_override("wayland"),
            Ok(Some(LinuxBackend::Wayland))
        );
        assert_eq!(
            parse_linux_backend_override(" Wayland "),
            Ok(Some(LinuxBackend::Wayland))
        );
        assert_eq!(
            parse_linux_backend_override("X11"),
            Ok(Some(LinuxBackend::X11))
        );
        assert_eq!(parse_linux_backend_override("unknown"), Err(()));

        // Unset override defers to winit's automatic backend selection (Wayland when
        // available, falling back to X11), including on WSL.
        assert_eq!(resolve_linux_backend(None), LinuxBackend::Auto);

        // Explicit overrides take precedence.
        assert_eq!(
            resolve_linux_backend(Some(LinuxBackend::Wayland)),
            LinuxBackend::Wayland
        );
        assert_eq!(
            resolve_linux_backend(Some(LinuxBackend::X11)),
            LinuxBackend::X11
        );

        // Custom in-app titlebar activates only on WSL when Wayland is selected
        // (or auto-selected with WAYLAND_DISPLAY).
        assert!(should_use_custom_titlebar(true, LinuxBackend::Wayland, false));
        assert!(should_use_custom_titlebar(true, LinuxBackend::Auto, true));
        assert!(!should_use_custom_titlebar(true, LinuxBackend::Auto, false));
        assert!(!should_use_custom_titlebar(true, LinuxBackend::X11, true));
        assert!(!should_use_custom_titlebar(false, LinuxBackend::Wayland, true));
        assert!(!should_use_custom_titlebar(false, LinuxBackend::Auto, true));

        // DRM device name parsing and sort order (renderD<N> before card<N>, numeric order).
        assert_eq!(drm_device_sort_key("renderD128"), Some((0, 128)));
        assert_eq!(drm_device_sort_key("renderD129"), Some((0, 129)));
        assert_eq!(drm_device_sort_key("card0"), Some((1, 0)));
        assert_eq!(drm_device_sort_key("card1"), Some((1, 1)));
        assert!(drm_device_sort_key("renderD128") < drm_device_sort_key("renderD129"));
        assert!(drm_device_sort_key("renderD129") < drm_device_sort_key("card0"));
        assert!(drm_device_sort_key("card2") < drm_device_sort_key("card10"));
        assert_eq!(drm_device_sort_key("card"), None);
        assert_eq!(drm_device_sort_key("renderD"), None);
        assert_eq!(drm_device_sort_key("card0a"), None);
        assert_eq!(drm_device_sort_key("card0-DP-1"), None);
        assert_eq!(drm_device_sort_key("controlD64"), None);

        // Virtual DRM target matching handles vgem/vkms variants case-insensitively.
        assert!(is_virtual_drm_target(Path::new("../../../vgem")));
        assert!(is_virtual_drm_target(Path::new("../../../VGEM")));
        assert!(is_virtual_drm_target(Path::new("../../../vgem.0")));
        assert!(is_virtual_drm_target(Path::new("../../../vkms")));
        assert!(is_virtual_drm_target(Path::new("../../../vkms.0")));
        assert!(is_virtual_drm_target(Path::new("../../../vkms-custom")));
        assert!(!is_virtual_drm_target(Path::new("../../../0000:00:02.0")));
        assert!(!is_virtual_drm_target(Path::new("../../../i915")));

        // DRM GPU device detection recognizes accessible, non-virtual renderD<N>/card<N> nodes.
        let dri_dir = tempfile::tempdir().unwrap();
        let sys_drm = tempfile::tempdir().unwrap();
        assert!(!dir_has_drm_gpu_device(
            &dri_dir.path().join("missing"),
            sys_drm.path()
        ));
        assert!(!dir_has_drm_gpu_device(dri_dir.path(), sys_drm.path()));
        std::fs::write(dri_dir.path().join("by-path"), "").unwrap();
        std::fs::write(dri_dir.path().join("card0-DP-1"), "").unwrap();
        assert!(!dir_has_drm_gpu_device(dri_dir.path(), sys_drm.path()));

        // Missing sysfs metadata fails open (e.g. minimal containers without /sys).
        let card0_node = dri_dir.path().join("card0");
        std::fs::write(&card0_node, "").unwrap();
        assert!(dir_has_drm_gpu_device(
            dri_dir.path(),
            &sys_drm.path().join("absent")
        ));

        #[cfg(unix)]
        {
            use std::os::unix::fs::{symlink, PermissionsExt};

            // Virtual software-only DRM devices (vgem/vkms) are excluded via `device`
            // or `device/driver` symlinks in sysfs.
            let card0_sys = sys_drm.path().join("card0");
            std::fs::create_dir_all(&card0_sys).unwrap();
            symlink("../../../vgem", card0_sys.join("device")).unwrap();
            assert!(!dir_has_drm_gpu_device(dri_dir.path(), sys_drm.path()));

            let card1_node = dri_dir.path().join("card1");
            std::fs::write(&card1_node, "").unwrap();
            let card1_dev_dir = sys_drm.path().join("card1").join("device");
            std::fs::create_dir_all(&card1_dev_dir).unwrap();
            symlink("../../../../bus/platform/drivers/vkms", card1_dev_dir.join("driver"))
                .unwrap();
            assert!(!dir_has_drm_gpu_device(dri_dir.path(), sys_drm.path()));

            // A real PCI DRM node with read/write access counts as a hardware GPU.
            let render_node = dri_dir.path().join("renderD128");
            std::fs::write(&render_node, "").unwrap();
            let render_sys = sys_drm.path().join("renderD128");
            std::fs::create_dir_all(&render_sys).unwrap();
            symlink("../../../0000:00:02.0", render_sys.join("device")).unwrap();
            assert!(dir_has_drm_gpu_device(dri_dir.path(), sys_drm.path()));

            // Unwritable nodes (e.g. missing render group membership) are rejected.
            std::fs::set_permissions(&render_node, std::fs::Permissions::from_mode(0o444))
                .unwrap();
            if std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&render_node)
                .is_err()
            {
                assert!(!dir_has_drm_gpu_device(dri_dir.path(), sys_drm.path()));
            }
            std::fs::set_permissions(&render_node, std::fs::Permissions::from_mode(0o644))
                .unwrap();
        }

        // Software-GL fallback activates only when no usable DRM GPU is present and
        // no explicit Mesa/Gallium override is configured.
        let no_overrides = GlEnvOverrides::default();
        assert!(should_force_software_gl(no_overrides, || false));
        assert!(!should_force_software_gl(no_overrides, || true));
        assert!(!should_force_software_gl(
            GlEnvOverrides {
                libgl_always_software: true,
                ..no_overrides
            },
            || unreachable!("GL override should skip DRM probe")
        ));
        assert!(!should_force_software_gl(
            GlEnvOverrides {
                gallium_driver: true,
                ..no_overrides
            },
            || unreachable!("GL override should skip DRM probe")
        ));
        assert!(!should_force_software_gl(
            GlEnvOverrides {
                mesa_loader_driver_override: true,
                ..no_overrides
            },
            || unreachable!("GL override should skip DRM probe")
        ));
    }

    #[test]
    fn repaint_notifier_delivers_pending_and_live_repaints() {
        let notifier = RepaintNotifier::new();
        // A repaint requested before attach is queued until the context is attached.
        notifier.request_repaint();
        assert!(notifier.state.lock().unwrap().pending);

        let ctx = egui::Context::default();
        let repaints = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&repaints);
        ctx.set_request_repaint_callback(move |_| {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        });

        notifier.attach(ctx);
        assert!(!notifier.state.lock().unwrap().pending);
        assert_eq!(repaints.load(std::sync::atomic::Ordering::SeqCst), 1);

        // Live repaints on an already-attached notifier forward directly to the context.
        let live_ctx = egui::Context::default();
        let live_repaints = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let live_counter = Arc::clone(&live_repaints);
        live_ctx.set_request_repaint_callback(move |_| {
            live_counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        });
        let live_notifier = RepaintNotifier::from_ctx(live_ctx);
        live_notifier.request_repaint();
        assert_eq!(live_repaints.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn parse_git_diff_cli_spec_rejects_local_errors_synchronously() {
        let non_repo = tempfile::tempdir().unwrap();
        let non_repo_args: Vec<OsString> = vec![
            "contra".into(),
            "-C".into(),
            non_repo.path().as_os_str().to_os_string(),
            "--git-diff".into(),
        ];
        assert!(
            parse_git_diff_cli_spec(&non_repo_args).is_err(),
            "non-git directory must fail synchronously before GUI launch"
        );

        let repo = tempfile::tempdir().unwrap();
        let run_git = |args: &[&str]| {
            let st = Command::new("git")
                .current_dir(repo.path())
                .args(args)
                .status()
                .unwrap();
            assert!(st.success(), "git {args:?} failed");
        };
        run_git(&["init", "-q"]);
        run_git(&["config", "user.email", "test@example.com"]);
        run_git(&["config", "user.name", "Test User"]);
        std::fs::write(repo.path().join("f.txt"), "v1\n").unwrap();
        run_git(&["add", "f.txt"]);
        run_git(&["commit", "-q", "-m", "c1"]);
        std::fs::write(repo.path().join("f.txt"), "v2\n").unwrap();
        run_git(&["add", "f.txt"]);
        run_git(&["commit", "-q", "-m", "c2"]);

        let cached_range: Vec<OsString> = vec![
            "contra".into(),
            "-C".into(),
            repo.path().as_os_str().to_os_string(),
            "--git-diff".into(),
            "--cached".into(),
            "HEAD^..HEAD".into(),
        ];
        assert!(parse_git_diff_cli_spec(&cached_range).is_err());

        let all_sub_with_rev: Vec<OsString> = vec![
            "contra".into(),
            "-C".into(),
            repo.path().as_os_str().to_os_string(),
            "--git-diff".into(),
            "--all-submodules".into(),
            "HEAD^..HEAD".into(),
        ];
        assert!(parse_git_diff_cli_spec(&all_sub_with_rev).is_err());

        let all_sub_with_cached: Vec<OsString> = vec![
            "contra".into(),
            "-C".into(),
            repo.path().as_os_str().to_os_string(),
            "--git-diff".into(),
            "--all-submodules".into(),
            "--cached".into(),
        ];
        assert!(parse_git_diff_cli_spec(&all_sub_with_cached).is_err());

        // Valid `--cached <commit> <pathspec>` must still succeed synchronously.
        let cached_commit_path: Vec<OsString> = vec![
            "contra".into(),
            "-C".into(),
            repo.path().as_os_str().to_os_string(),
            "--git-diff".into(),
            "--cached".into(),
            "HEAD".into(),
            "f.txt".into(),
        ];
        assert!(parse_git_diff_cli_spec(&cached_commit_path).is_ok());
    }

    #[test]
    fn clear_inherited_gl_fallback_removes_var_only_when_forced() {
        let mut unaffected = Command::new("true");
        apply_gl_fallback_env_cleanup(&mut unaffected, false);
        assert!(
            !unaffected
                .get_envs()
                .any(|(k, _)| k == "LIBGL_ALWAYS_SOFTWARE"),
            "user-supplied LIBGL_ALWAYS_SOFTWARE must not be removed"
        );

        let mut cleaned = Command::new("true");
        apply_gl_fallback_env_cleanup(&mut cleaned, true);
        assert!(
            cleaned
                .get_envs()
                .any(|(k, v)| k == "LIBGL_ALWAYS_SOFTWARE" && v.is_none()),
            "contra-injected LIBGL_ALWAYS_SOFTWARE must be removed from child commands"
        );
    }

    #[test]
    fn parse_alt_drag_env_enables_only_for_one() {
        assert!(!parse_alt_drag_env(None));
        assert!(!parse_alt_drag_env(Some(OsStr::new(""))));
        assert!(!parse_alt_drag_env(Some(OsStr::new("0"))));
        assert!(!parse_alt_drag_env(Some(OsStr::new("false"))));
        assert!(!parse_alt_drag_env(Some(OsStr::new("true"))));
        assert!(!parse_alt_drag_env(Some(OsStr::new("2"))));
        assert!(parse_alt_drag_env(Some(OsStr::new("1"))));
        assert!(parse_alt_drag_env(Some(OsStr::new(" 1 "))));
    }

    #[test]
    fn cli_rejects_removed_git_log_flag() {
        assert!(Cli::try_parse_from(["contra", "--git-log"]).is_err());
    }

    #[test]
    fn cli_wait_flag_works_in_normal_and_git_diff_modes_without_shadowing_git_args() {
        // Default mode omits `--wait`; `--wait` enables waiting; `-w` is not a contra flag.
        let default_cli = Cli::try_parse_from(["contra"]).unwrap();
        assert!(!default_cli.wait);

        let wait_cli = Cli::try_parse_from(["contra", "--wait", "a.txt", "b.txt"]).unwrap();
        assert!(wait_cli.wait);
        assert_eq!(
            wait_cli.paths,
            vec![PathBuf::from("a.txt"), PathBuf::from("b.txt")]
        );

        let label_wait = Cli::try_parse_from(["contra", "-L", "--wait", "a.txt", "b.txt"]).unwrap();
        assert!(!label_wait.wait);
        assert_eq!(label_wait.labels, vec!["--wait".to_owned()]);

        assert!(Cli::try_parse_from(["contra", "-w"]).is_err());

        // `--git-diff` mode consumes `--wait` both before and after `--git-diff`,
        // while preserving `-w`, `-S --wait`, and pathspecs after `--`.
        let repo = tempfile::tempdir().unwrap();
        let st = Command::new("git")
            .env("LC_ALL", "C")
            .arg("-C")
            .arg(repo.path())
            .args(["init", "-q"])
            .status()
            .unwrap();
        assert!(st.success());

        let before = parse_git_diff_cli_args(&[
            "contra".into(),
            "--wait".into(),
            "-C".into(),
            repo.path().as_os_str().to_os_string(),
            "--git-diff".into(),
            "-w".into(),
        ])
        .unwrap();
        assert!(before.wait);
        assert_eq!(before.spec.raw_diff_args, vec![OsString::from("-w")]);

        let after = parse_git_diff_cli_args(&[
            "contra".into(),
            "-C".into(),
            repo.path().as_os_str().to_os_string(),
            "--git-diff".into(),
            "--wait".into(),
            "-S".into(),
            "--wait".into(),
        ])
        .unwrap();
        assert!(after.wait);
        assert_eq!(
            after.spec.raw_diff_args,
            vec![OsString::from("-S"), OsString::from("--wait")]
        );

        let pickaxe_only = parse_git_diff_cli_args(&[
            "contra".into(),
            "-C".into(),
            repo.path().as_os_str().to_os_string(),
            "--git-diff".into(),
            "-S".into(),
            "--wait".into(),
        ])
        .unwrap();
        assert!(!pickaxe_only.wait);
        assert_eq!(
            pickaxe_only.spec.raw_diff_args,
            vec![OsString::from("-S"), OsString::from("--wait")]
        );

        let pathspec_wait = parse_git_diff_cli_args(&[
            "contra".into(),
            "-C".into(),
            repo.path().as_os_str().to_os_string(),
            "--git-diff".into(),
            "--".into(),
            "--wait".into(),
        ])
        .unwrap();
        assert!(!pathspec_wait.wait);
        assert_eq!(
            pathspec_wait.spec.raw_diff_args,
            vec![OsString::from("--"), OsString::from("--wait")]
        );
    }

    #[test]
    fn cli_update_flag_parses_standalone_and_rejects_other_args() {
        // Standalone `--update` returns `CliOutcome::Update`.
        let standalone: Vec<OsString> = ["contra", "--update"]
            .into_iter()
            .map(OsString::from)
            .collect();
        assert!(matches!(parse_cli(&standalone, false), CliOutcome::Update));

        // `--update` still allows `--help` / `--version`.
        for info_flag in ["--help", "--version"] {
            let err = Cli::try_parse_from(["contra", "--update", info_flag]).unwrap_err();
            assert_eq!(err.exit_code(), 0, "expected exit 0 for {info_flag}");
        }

        // `--update` conflicts with paths and other contra flags.
        for conflicting in [
            vec!["contra", "--update", "a.txt"],
            vec!["contra", "--update", "--wait"],
            vec!["contra", "--update", "-L", "lbl"],
            vec!["contra", "--update", "-o", "out.txt"],
            vec!["contra", "--update", "--include-untracked"],
        ] {
            assert!(
                Cli::try_parse_from(&conflicting).is_err(),
                "expected conflict for {conflicting:?}"
            );
        }

        // `-L --update` treats `--update` as the label value rather than the flag.
        let label_update =
            Cli::try_parse_from(["contra", "-L", "--update", "a.txt", "b.txt"]).unwrap();
        assert!(!label_update.update);
        assert_eq!(label_update.labels, vec!["--update".to_owned()]);

        // `--update` is rejected in `--git-diff` mode unless passed as a pickaxe value
        // or after the `--` pathspec separator.
        let repo = tempfile::tempdir().unwrap();
        let st = Command::new("git")
            .env("LC_ALL", "C")
            .arg("-C")
            .arg(repo.path())
            .args(["init", "-q"])
            .status()
            .unwrap();
        assert!(st.success());

        for rejected in [
            vec![
                OsString::from("contra"),
                OsString::from("--update"),
                OsString::from("-C"),
                repo.path().as_os_str().to_os_string(),
                OsString::from("--git-diff"),
            ],
            vec![
                OsString::from("contra"),
                OsString::from("-C"),
                repo.path().as_os_str().to_os_string(),
                OsString::from("--git-diff"),
                OsString::from("--update"),
            ],
        ] {
            assert!(
                parse_git_diff_cli_args(&rejected).is_err(),
                "expected error for {rejected:?}"
            );
        }

        let pickaxe_update = parse_git_diff_cli_args(&[
            "contra".into(),
            "-C".into(),
            repo.path().as_os_str().to_os_string(),
            "--git-diff".into(),
            "-S".into(),
            "--update".into(),
        ])
        .unwrap();
        assert_eq!(
            pickaxe_update.spec.raw_diff_args,
            vec![OsString::from("-S"), OsString::from("--update")]
        );

        let pathspec_update = parse_git_diff_cli_args(&[
            "contra".into(),
            "-C".into(),
            repo.path().as_os_str().to_os_string(),
            "--git-diff".into(),
            "--".into(),
            "--update".into(),
        ])
        .unwrap();
        assert_eq!(
            pathspec_update.spec.raw_diff_args,
            vec![OsString::from("--"), OsString::from("--update")]
        );
    }

    #[test]
    fn cli_check_update_flag_parses_standalone_and_rejects_other_args() {
        let standalone: Vec<OsString> = ["contra", "--check-update"]
            .into_iter()
            .map(OsString::from)
            .collect();
        assert!(matches!(parse_cli(&standalone, false), CliOutcome::CheckUpdate));

        for info_flag in ["--help", "--version"] {
            let err = Cli::try_parse_from(["contra", "--check-update", info_flag]).unwrap_err();
            assert_eq!(err.exit_code(), 0, "expected exit 0 for {info_flag}");
        }

        for conflicting in [
            vec!["contra", "--check-update", "a.txt"],
            vec!["contra", "--check-update", "--wait"],
            vec!["contra", "--check-update", "--update"],
            vec!["contra", "--check-update", "--repo"],
        ] {
            assert!(
                Cli::try_parse_from(&conflicting).is_err(),
                "expected conflict for {conflicting:?}"
            );
        }

        let repo = tempfile::tempdir().unwrap();
        let st = Command::new("git")
            .env("LC_ALL", "C")
            .arg("-C")
            .arg(repo.path())
            .args(["init", "-q"])
            .status()
            .unwrap();
        assert!(st.success());

        assert!(parse_git_diff_cli_args(&[
            "contra".into(),
            "-C".into(),
            repo.path().as_os_str().to_os_string(),
            "--git-diff".into(),
            "--check-update".into(),
        ])
        .is_err());

        let ver_err = Cli::try_parse_from(["contra", "--version"]).unwrap_err();
        assert_eq!(ver_err.exit_code(), 0);
        let ver_text = ver_err.to_string();
        assert!(ver_text.contains(env!("CARGO_PKG_VERSION")));
        if let Some(short) = self_update::build_info().short_commit() {
            assert!(ver_text.contains(short), "version output missing commit: {ver_text}");
        }
    }

    #[test]
    fn cli_repo_and_repo_top_flags_parse_resolve_and_validate_conflicts() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("android_tree");
        let subdir = ws.join("frameworks/base");
        let env_ws = tmp.path().join("env_android_tree");
        let plain = tmp.path().join("not_a_repo");
        std::fs::create_dir_all(ws.join(".repo")).unwrap();
        std::fs::create_dir_all(&subdir).unwrap();
        std::fs::create_dir_all(env_ws.join(".repo")).unwrap();
        std::fs::create_dir_all(&plain).unwrap();
        let expected_top = ws.canonicalize().unwrap();
        let expected_env_top = env_ws.canonicalize().unwrap();

        // `--repo` uses `$ANDROID_BUILD_TOP` first when set.
        let repo_only: Vec<OsString> = ["contra", "--repo"]
            .into_iter()
            .map(OsString::from)
            .collect();
        match parse_cli_with_env(&repo_only, false, Some(env_ws.as_os_str()), Some(&subdir)) {
            CliOutcome::Launch {
                target: LaunchTarget::RepoTop { repo_top },
                wait,
            } => {
                assert_eq!(repo_top, expected_env_top);
                assert!(!wait);
            }
            _ => panic!("expected LaunchTarget::RepoTop from ANDROID_BUILD_TOP"),
        }

        // `--repo` falls back to walking up from cwd when `$ANDROID_BUILD_TOP` is unset.
        match parse_cli_with_env(&repo_only, false, None, Some(&subdir)) {
            CliOutcome::Launch {
                target: LaunchTarget::RepoTop { repo_top },
                wait,
            } => {
                assert_eq!(repo_top, expected_top);
                assert!(!wait);
            }
            _ => panic!("expected LaunchTarget::RepoTop from cwd walk"),
        }

        // `--repo --wait` works cleanly.
        let repo_wait: Vec<OsString> = ["contra", "--repo", "--wait"]
            .into_iter()
            .map(OsString::from)
            .collect();
        match parse_cli_with_env(&repo_wait, false, Some(env_ws.as_os_str()), Some(&plain)) {
            CliOutcome::Launch {
                target: LaunchTarget::RepoTop { repo_top },
                wait,
            } => {
                assert_eq!(repo_top, expected_env_top);
                assert!(wait);
            }
            _ => panic!("expected LaunchTarget::RepoTop with --wait"),
        }

        // `--repo --repo-top <DIR>` and `--repo-top=<SUBDIR>` override `$ANDROID_BUILD_TOP`.
        let combined_args: Vec<OsString> = vec![
            "contra".into(),
            "--repo".into(),
            "--repo-top".into(),
            ws.as_os_str().to_os_string(),
        ];
        match parse_cli_with_env(&combined_args, false, Some(env_ws.as_os_str()), Some(&plain)) {
            CliOutcome::Launch {
                target: LaunchTarget::RepoTop { repo_top },
                wait,
            } => {
                assert_eq!(repo_top, expected_top);
                assert!(!wait);
            }
            _ => panic!("expected LaunchTarget::RepoTop"),
        }

        let mut eq_arg = OsString::from("--repo-top=");
        eq_arg.push(subdir.as_os_str());
        let sub_args: Vec<OsString> = vec!["contra".into(), eq_arg, "--wait".into()];
        match parse_cli_with_env(&sub_args, false, Some(env_ws.as_os_str()), Some(&plain)) {
            CliOutcome::Launch {
                target: LaunchTarget::RepoTop { repo_top },
                wait,
            } => {
                assert_eq!(repo_top, expected_top);
                assert!(wait);
            }
            _ => panic!("expected LaunchTarget::RepoTop with --wait"),
        }

        // Non-repo directory fails synchronously with exit code 2.
        let plain_args: Vec<OsString> = vec![
            "contra".into(),
            "--repo-top".into(),
            plain.as_os_str().to_os_string(),
        ];
        assert!(matches!(
            parse_cli_with_env(&plain_args, false, None, Some(&plain)),
            CliOutcome::Error { code: 2, .. }
        ));
        assert!(matches!(
            parse_cli_with_env(&repo_only, false, None, Some(&plain)),
            CliOutcome::Error { code: 2, .. }
        ));

        // Missing/empty `--repo-top` values fail at clap parse time with exit code 2.
        for bad_val in [
            vec![OsString::from("contra"), OsString::from("--repo-top")],
            vec![OsString::from("contra"), OsString::from("--repo-top=")],
            vec![
                OsString::from("contra"),
                OsString::from("--repo-top"),
                OsString::from(""),
            ],
        ] {
            assert!(
                Cli::try_parse_from(&bad_val).is_err(),
                "expected clap error for {bad_val:?}"
            );
            assert!(
                matches!(
                    parse_cli_with_env(&bad_val, true, None, Some(&plain)),
                    CliOutcome::Error { code: 2, .. }
                ),
                "expected detached error for {bad_val:?}"
            );
        }

        // Rejects conflicting paths, `-L`, `-o`, `-C`/`--git-repo`, `--include-untracked`, and `--git-diff`.
        for conflicting in [
            vec![
                OsString::from("contra"),
                OsString::from("--repo"),
                OsString::from("extra"),
            ],
            vec![
                OsString::from("contra"),
                OsString::from("foo"),
                OsString::from("--repo-top"),
                ws.as_os_str().to_os_string(),
            ],
            vec![
                OsString::from("contra"),
                OsString::from("--repo"),
                OsString::from("-C"),
                ws.as_os_str().to_os_string(),
            ],
            vec![
                OsString::from("contra"),
                OsString::from("--repo-top"),
                ws.as_os_str().to_os_string(),
                OsString::from("--git-repo"),
                ws.as_os_str().to_os_string(),
            ],
            vec![
                OsString::from("contra"),
                OsString::from("--repo-top"),
                ws.as_os_str().to_os_string(),
                OsString::from("extra"),
            ],
            vec![
                OsString::from("contra"),
                OsString::from("--repo"),
                OsString::from("-L"),
                OsString::from("lbl"),
            ],
            vec![
                OsString::from("contra"),
                OsString::from("--repo"),
                OsString::from("-o"),
                OsString::from("out.txt"),
            ],
            vec![
                OsString::from("contra"),
                OsString::from("--repo"),
                OsString::from("--include-untracked"),
            ],
            vec![
                OsString::from("contra"),
                OsString::from("--repo"),
                OsString::from("--git-diff"),
            ],
            vec![
                OsString::from("contra"),
                OsString::from("--git-diff"),
                OsString::from("--repo"),
            ],
            vec![
                OsString::from("contra"),
                OsString::from("--repo-top"),
                ws.as_os_str().to_os_string(),
                OsString::from("--git-diff"),
            ],
            vec![
                OsString::from("contra"),
                OsString::from("--git-diff"),
                OsString::from("--repo-top"),
            ],
        ] {
            assert!(
                matches!(
                    parse_cli_with_env(&conflicting, false, None, Some(&plain)),
                    CliOutcome::Error { code: 2, .. }
                ),
                "expected error for {conflicting:?}"
            );
        }

        // `--update` conflicts with `--repo` and `--repo-top`.
        assert!(Cli::try_parse_from(["contra", "--update", "--repo"]).is_err());
        assert!(Cli::try_parse_from(["contra", "--update", "--repo-top", "/tmp"]).is_err());

        // `--repo` and `--repo-top` still pass through in `--git-diff` as pickaxe values or after `--`.
        let git_repo = tmp.path().join("git_repo");
        std::fs::create_dir_all(&git_repo).unwrap();
        let st = Command::new("git")
            .env("LC_ALL", "C")
            .arg("-C")
            .arg(&git_repo)
            .args(["init", "-q"])
            .status()
            .unwrap();
        assert!(st.success());

        for flag in ["--repo", "--repo-top"] {
            let pickaxe = parse_git_diff_cli_args(&[
                "contra".into(),
                "-C".into(),
                git_repo.as_os_str().to_os_string(),
                "--git-diff".into(),
                "-S".into(),
                flag.into(),
            ])
            .unwrap();
            assert_eq!(
                pickaxe.spec.raw_diff_args,
                vec![OsString::from("-S"), OsString::from(flag)]
            );

            let pathspec = parse_git_diff_cli_args(&[
                "contra".into(),
                "-C".into(),
                git_repo.as_os_str().to_os_string(),
                "--git-diff".into(),
                "--".into(),
                flag.into(),
            ])
            .unwrap();
            assert_eq!(
                pathspec.spec.raw_diff_args,
                vec![OsString::from("--"), OsString::from(flag)]
            );
        }
    }

    #[test]
    fn cli_markdown_flag_opens_viewer_and_rejects_invalid_combinations() {
        let tmp = tempfile::tempdir().unwrap();
        let md_file = tmp.path().join("README.md");
        std::fs::write(&md_file, "# Hello\n").unwrap();

        for flag in ["--markdown", "--md"] {
            let outcome = parse_cli_with_env(
                &[
                    OsString::from("contra"),
                    OsString::from(flag),
                    md_file.as_os_str().to_os_string(),
                ],
                false,
                None,
                Some(tmp.path()),
            );
            match outcome {
                CliOutcome::Launch {
                    target: LaunchTarget::Markdown { path },
                    wait: false,
                } => assert_eq!(path, md_file),
                _ => panic!("expected LaunchTarget::Markdown for {flag}"),
            }
        }

        // Reject missing path, directory, extra paths, and incompatible flags.
        for bad in [
            vec![OsString::from("contra"), OsString::from("--markdown")],
            vec![
                OsString::from("contra"),
                OsString::from("--markdown"),
                tmp.path().as_os_str().to_os_string(),
            ],
            vec![
                OsString::from("contra"),
                OsString::from("--markdown"),
                md_file.as_os_str().to_os_string(),
                md_file.as_os_str().to_os_string(),
            ],
            vec![
                OsString::from("contra"),
                OsString::from("--markdown"),
                OsString::from("--repo"),
                md_file.as_os_str().to_os_string(),
            ],
            vec![
                OsString::from("contra"),
                OsString::from("--markdown"),
                OsString::from("-L"),
                OsString::from("lbl"),
                md_file.as_os_str().to_os_string(),
            ],
            vec![
                OsString::from("contra"),
                OsString::from("--markdown"),
                OsString::from("-o"),
                md_file.as_os_str().to_os_string(),
                md_file.as_os_str().to_os_string(),
            ],
            vec![
                OsString::from("contra"),
                OsString::from("--markdown"),
                OsString::from("--git-diff"),
                md_file.as_os_str().to_os_string(),
            ],
            vec![
                OsString::from("contra"),
                OsString::from("--git-diff"),
                OsString::from("--md"),
            ],
        ] {
            assert!(
                matches!(
                    parse_cli_with_env(&bad, false, None, Some(tmp.path())),
                    CliOutcome::Error { code: 2, .. }
                ),
                "expected CLI error for {bad:?}"
            );
        }
    }
}
