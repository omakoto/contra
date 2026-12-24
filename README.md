# contra

A fast, pure-Rust desktop visual diff and merge tool inspired by Meld, built with `eframe`/`egui` (`glow`) and a custom virtualized `ropey`-backed text editor.

*Diff View*

<img src="screenshots/screenshot-diff.png" alt="Diff View" width="80%">

*Git Log View*

<img src="screenshots/screenshot-git-log.png" alt="Git Log View" width="80%">

## Summary

- **2-way file diff and merge** with side-by-side virtualized editing, curved cubic Bezier link maps, clickable copy (`→`/`←`) and delete (`×`) chunk actions (placed inline for single-line one-sided hunks), lazy token-level inline diff highlighting, cached outer diffmap overview strips, piecewise-linear scroll locking, and draggable link-map bars to resize panes (minimum 8 text columns per pane; double-click a bar to reset; 2-way and 3-way splits persisted separately in settings).
- **Move detection** (`Off`, `Exact`, `Exact (ignore indent)`, and `Fuzzy` modes selectable from the diff toolbar and persisted in settings) that splits partially moved hunks, highlights moved blocks in a distinct color across panes and overview maps, draws source-to-destination Bezier curves with partner jump buttons (`↓`/`↑`), and computes inline diffs for moved-and-edited blocks in `Fuzzy` mode.
- **3-way file diff and merge** with concurrent pairwise diffing (`Left ↔ Middle` and `Middle ↔ Right`), overlapping/touching conflict highlighting on the middle pane (ignoring identical 1-to-1 convergent edits, including under whitespace-ignore mode), symmetric conflict cluster counts, and optional `-o`/`--output` save target for the middle pane.
- **2-way directory comparison** powered by a cancellable parallel `rayon` walker with symlink safety (follows symlinks to regular files; compares other symlinks by link target without traversing symlinked dirs), Unix hard-link `(dev, ino)` short-circuiting, thread-local 64 KiB chunked byte comparison, an optional size+mtime fast check, configurable shell-glob/brace file filters (filtering `.git` and other VCS directories by default via the `Version Control` preset), lazy one-sided subdirectory expansion, asynchronous inline per-file line-delta badges (`(+added, -removed)` / `(binary)`), status/name filters backed by descendant status bitmasks, and a virtualized tree view.
- **Git VCS & native commit diff view** backed by the `git` CLI (`git status --porcelain=v1 -z -uall`, `git diff -z --raw`, `git diff -z --numstat`, and `git cat-file blob`) with **no temporary directory extraction**. Displays changes in a collapsible directory tree with rename/copy pairing, asynchronous inline per-file line-delta badges (`(+added, -removed)` / `(binary)`), live refresh (`Ctrl+R`/`F5`), working-tree Revert/Delete actions (with Yes/No confirmation defaulting to No), and a right-click context menu. Supports `contra <file>` (`HEAD` vs. working tree), `[Local changes]` from the integrated Git log (status vs. `HEAD`), and `contra --git-diff` for arbitrary commit ranges (`A..B`, `A...B`), `--cached`/`--staged`, `--include-untracked`, and `--all-submodules`. During commit-to-commit or `--cached`/`--staged` diffs, when the right-pane file (edited or newly added) is byte-for-byte identical to the current regular working-tree file, the right pane automatically binds to the working-tree file as editable (`(Worktree)`). For Git LFS pointer panes (Git blobs or unsmudged pointer files inside a Git repository), an independent non-persisted **LFS content** checkbox in the pane header optionally previews the actual cached object read-only without automatic network fetches, prompting whether to fetch the object from the remote (`git lfs smudge`) when it is not yet in the local LFS cache.
- **Integrated git log** (`contra` inside a Git repository opens the repo root log; `contra <DIR>` opens the log scoped to `<DIR>`) with a cancellable, streaming virtualized commit list (short hash, timestamp, author email, branch/upstream-base decorations, and subject) and a resizable, bounded ANSI-colored preview pane whose height is persisted in settings. Supports single-commit diffs (`Enter`), inclusive two-commit or working-tree range diffs (`Tab` to toggle a base commit, then `Enter`), special entries for `[All submodules]`, `[Local changes]`, `[Parent]`, dirty submodules, and an in-place `[Submodules]` switcher, plus **Inject** (`Ctrl+K`, fix up a commit with selected dirty files) and **Amend commit message** (`Ctrl+G`, edit in the built-in editor with an option to open in the configured external editor and auto-reload saves), both guarded against rewriting commits already reachable from any remote branch (`@{u}`, `@{push}`, or `refs/remotes/*`).
- **Android `repo` workspace view** (`contra --repo [--repo-top <DIR>]`, `contra --repo-top <DIR>`, or automatically via `contra` / `contra <DIR>` when the target directory is not inside a Git repo but has `.repo/` at or above it) discovers Git projects from `.repo/project.list` when fresh (falling back to `repo list -p`) and inspects every project concurrently on a bounded multi-threaded Rayon pool using `posix_spawn`. When `--repo-top` is omitted with `--repo`, it checks `$ANDROID_BUILD_TOP` first and falls back to walking up from the current directory to find `.repo/`. Shows changed projects (dirty working tree/index files, `HEAD` not matching any remote ref, or scan errors) sorted alphabetically by default with live `(scanned/total)` toolbar progress, a **Show all projects** toggle, case-insensitive path/branch filtering (`Ctrl+F`), a resizable ANSI-colored `git status` + local/recent commits preview pane, and `Enter` / double-click (`Shift+Enter` for deferred background tabs) to open a Git commit log tab for any project while keeping the workspace overview tab open.
- **Syntax highlighting** powered by `syntect` and `two-face` (`bat`'s extended Sublime Text grammar set, including TypeScript/TSX, TOML, Kotlin, Protobuf, Dockerfile, and more, plus bundled Android Blueprint `*.bp` syntax, embedded in the binary with no external syntax files), with automatic detection by custom filename/glob rules (`Settings -> Supported filetypes`), filename/extension, or first line, per-pane syntax overrides, live toggle in Settings and the diff `UI` toolbar, and built-in syntax themes paired with each of the 8 pre-made dark/light themes.
- **Editing & file safety**:
  - Editable panes with LF/CRLF/CR line-ending detection, configurable tab width (`1–32`, default `8`), IME composition (`Preedit`/`Commit`) and automatic system CJK fallback font discovery (`fc-match`), mouse drag and double/triple-click selection, right-click context menu, clipboard support, per-pane syntax selector dropdown, bounded/coalesced undo-redo with accurate dirty tracking, find & replace bar with Unicode-safe wrapping search, 8 pre-made dark/light themes, external disk-change conflict checks on save (overwrite or reload), and unsaved-changes confirmation prompts on reload and tab/window close (preserving open tabs/window if saving fails).
  - Probes the first 8 KiB for NUL bytes and reads non-binary inputs in a single pass without seeking so non-seekable paths (such as FIFOs and shell process substitutions) load cleanly; binary (NUL) and invalid-UTF-8 files open read-only with a warning banner.
  - Atomic saves via a sibling temporary file, preserving permissions and resolving symlink targets before replacing.
- **Large-file responsiveness**:
  - Background coalescing, debounced `imara-diff` worker (Histogram or Myers, plus configurable whitespace-ignore modes, blank-line trimming, and regex text filters) using generation tags so stale or pre-reload diffs are dropped.
  - O(1) persistent `ropey::Rope` snapshots handed to the worker without copying full buffers on the UI thread.
  - Viewport-virtualized editor rendering with cached row `Galley`s (re-parsing skipped on repaints when epoch and decorations are unchanged).
  - Lazy checkpointed `syntect` highlighting (256-line stride, 6 ms per-frame catch-up budget when jumping deep into large files, 4 KiB per-line guard).
  - Bounded inline token diffing (skipped for chunks over 64 lines or 16 KiB combined).

## How to install

Requires Rust `1.86+` and standard Linux X11/Wayland/OpenGL runtime libraries (`libGL`/`libEGL`, `libxkbcommon`). Cargo installs the binary into `~/.cargo/bin/contra`.

Directly from GitHub:

```bash
cargo install --git https://github.com/omakoto/contra --locked
```

From a local clone (installs `~/.cargo/bin/contra` plus Linux `.desktop` entry and `hicolor` app icons):

```bash
./01-install.sh
```

Or binary only via Cargo:

```bash
cargo install --path . --locked
```

## Building

```bash
cargo build --release
```

The release binary is written to `target/release/contra`.

## Usage

```text
contra [OPTIONS] [PATH]...
contra [--wait] --repo [--repo-top <DIR>]
contra [--wait] [-C <DIR>] --git-diff [--git-repo <DIR>] [--include-untracked] [--all-submodules] [--no-rename-detection] [GIT_DIFF_ARGS...]

Options:
  -L, --label <LABEL>     Custom pane label (repeatable, matched positionally)
  -o, --output <OUTFILE>  Save target for merged output (middle in 3-way, right in 2-way)
      --git-diff          Open a native Git diff tree view (forwards remaining args to `git diff`)
      --include-untracked With `--git-diff`, include untracked files when diffing against working tree
      --all-submodules    With `--git-diff`, diff HEAD vs. working tree across repo & initialized submodules
      --no-rename-detection With `--git-diff`, disable Git rename detection (`--no-renames`)
  -C, --git-repo <DIR>    With `--git-diff`, run Git inside `<DIR>` instead of cwd (`-C` must appear before `--git-diff`)
      --repo              Open an Android `repo` workspace overview (uses `--repo-top`, `$ANDROID_BUILD_TOP`, or walks up from cwd to find `.repo/`)
      --repo-top <DIR>    Android `repo` workspace directory (implies `--repo`)
      --wait              Stay attached to the terminal until the window closes (default detaches after startup)
      --update            Update `contra` to the latest version using `cargo install`
      --check-update      Check whether a newer version of `contra` is available
  -h, --help              Print help
  -V, --version           Print version (includes the built Git commit hash)
```

By default, `contra` validates CLI arguments, launches the GUI window in a detached session, and returns control to the terminal as soon as window initialization succeeds (display/startup errors are still printed with a non-zero exit code). Pass `--wait` to stay attached to the terminal until the window closes (required by tools such as `git difftool` and `git mergetool` that clean up temporary files or continue once the command exits).

Examples:

```bash
# Git commit log at repo root (when cwd is inside a Git repo), Android repo workspace (when cwd is in a `.repo` tree), or empty launcher
contra

# 2-way file diff
contra left.rs right.rs

# 3-way file merge writing middle-pane saves to merged.rs
contra local.rs base.rs remote.rs -o merged.rs

# 2-way directory comparison
contra dir_a dir_b

# Git commit log (repo or subdirectory), single-file diff against HEAD, or native commit/range diff
contra .
contra src/
contra src/main.rs
contra --git-diff HEAD~1..HEAD
contra --git-diff --include-untracked HEAD
contra --git-diff --all-submodules

# Android repo workspace overview (auto-detected when target dir is not a Git repo but has `.repo/` at/above it; or explicitly via `--repo` using `$ANDROID_BUILD_TOP` / cwd)
contra ~/android/main
contra --repo
contra --repo --repo-top /android/main
contra --repo-top /android/main
```

## Git Integration

Ensure `contra` is installed on your `PATH` (for example via `./01-install.sh` into `~/.cargo/bin/contra`), or substitute its full binary path below.

### 1. `git difftool` (recommended)

Keeps plain `git diff` in the terminal and registers `contra` for `git difftool` (passing `--wait` so Git keeps temporary diff files alive until you close the window):

```bash
git config --global diff.tool contra
git config --global difftool.prompt false
git config --global difftool.contra.cmd 'contra --wait -L "a/$MERGED" -L "b/$MERGED" "$LOCAL" "$REMOTE"'
```

Equivalent `~/.gitconfig` snippet (double quotes must be backslash-escaped in INI values):

```ini
[diff]
	tool = contra
[difftool]
	prompt = false
[difftool "contra"]
	cmd = contra --wait -L \"a/$MERGED\" -L \"b/$MERGED\" \"$LOCAL\" \"$REMOTE\"
```

Directory diff mode (`git difftool -d`) works with Git's default `--symlinks` layout because `contra` follows symlinks that target regular files without traversing symlinked directories.

Optionally, configure `git mergetool` as well:

```bash
git config --global merge.tool contra
git config --global mergetool.contra.cmd 'contra --wait -o "$MERGED" -L "LOCAL" -L "BASE" -L "REMOTE" "$LOCAL" "$BASE" "$REMOTE"'
```

### 2. `git diff` (`GIT_EXTERNAL_DIFF` / `diff.external`)

`contra` does not directly parse Git's 7-argument external diff invocation (`path old-file old-hex old-mode new-file new-hex new-mode`), so wrap it with `sh -c` (including `--wait` so Git waits before removing temporary files):

One-off invocation:

```bash
GIT_EXTERNAL_DIFF='sh -c '\''exec contra --wait -L "a/$1" -L "b/$1" "$2" "$5"'\'' --' git diff
```

Global config (overrides terminal `git diff` unless `--no-ext-diff` is passed, and opens changed files sequentially):

```bash
git config --global diff.external 'sh -c '\''exec contra --wait -L "a/$1" -L "b/$1" "$2" "$5"'\'' --'
```

## Shortcuts

Matches Meld's default accelerators for implemented actions:

- **Window / tabs**: `Ctrl+N` new comparison tab, `Ctrl+W` close active tab, `Ctrl+Q` quit, `F11` toggle fullscreen, `Alt+X` toggle maximize, `Alt+S` open or close Settings, `Ctrl+?` (`Shift+Ctrl+/`) open keyboard shortcuts, `Ctrl++` / `Ctrl+=` / `Ctrl+-` / `Ctrl+0` zoom in/out/reset (`0.1×`–`4.0×`, persisted in settings), `Ctrl+Tab` / `Shift+Ctrl+Tab` next/previous tab or Settings tab (wrapping around), `Tab` / `Shift+Tab` move focus inside Settings, `Ctrl+Alt+PageUp` / `Ctrl+Alt+PageDown` (or `Ctrl+PageUp` / `Ctrl+PageDown`) previous/next tab, `Shift+Ctrl+Alt+PageUp` / `Shift+Ctrl+Alt+PageDown` (or `Shift+Ctrl+PageUp` / `Shift+Ctrl+PageDown`) move tab left/right, `Alt+1`–`Alt+9` and `Alt+0` jump to tabs 1–10.
- **View actions**: `Ctrl+R` / `F5` reload or refresh, `Alt+E` open focused editor pane / Amend message in external editor (`Shift+Ctrl+O` in directory & Git trees), `F10` open context menu for the focused editor pane or selected tree/log row (with arrow-key navigation and `Enter`/`Space` activation), `Escape` stop current action (close Go to Line / find/replace bar or Settings dialog, cancel modal, cancel running scan/reload, or clear search highlights/status messages), `Alt+\` swap left and right panes (file diff) or directory roots (directory diff), `F9` toggle outer diffmap overview strips (file diff).
- **File navigation & search**: `Alt+Up` / `Ctrl+E` previous change, `Alt+Down` / `Ctrl+D` next change, `Ctrl+I` (or `Ctrl+J`) / `Ctrl+K` previous/next conflict (3-way), `Alt+PageUp` / `Alt+PageDown` previous/next pane, `Ctrl+G` jump to line number (`line` or `line:col`), `Ctrl+F` find (`Enter` / `Shift+Enter` inside find bar), `Ctrl+H` find & replace (`Enter` inside replace bar replaces current match and advances), `F3` find next, `Shift+F3` find previous.
- **Editing & chunk actions**: `Ctrl+S` save focused pane, `Shift+Ctrl+S` save focused pane to new path (native OS file dialog), `Shift+Ctrl+L` save all dirty panes, `Ctrl+Z` undo, `Shift+Ctrl+Z` (or `Ctrl+Y`) redo, `Ctrl+A` / `Alt+W` / `Ctrl+C` / `Ctrl+X` / `Ctrl+V` select all / select current word / clipboard, `Tab` / `Shift+Tab` indent selected lines / unindent line(s), `Ctrl+Left` / `Ctrl+Right` and `Ctrl+Backspace` / `Ctrl+Delete` word navigation/deletion, `Alt+Left` / `Alt+Right` push chunk left/right, `Shift+Alt+Left` / `Shift+Alt+Right` pull chunk from left/right pane into the focused pane, `Alt+[` / `Alt+]` copy chunk left/right above target, `Alt+;` / `Alt+'` copy chunk left/right below target, `Alt+Delete` delete chunk in focused pane.
- **Git commit log**: `Up`/`Down`/`PageUp`/`PageDown`/`Home`/`End` navigate commits and special entries (`[All submodules]`, `[Local changes]`, `[Parent]`, dirty submodules, `[Submodules]`), `Tab` toggles a base commit (or `[Local changes]`), `Enter` or double-click opens the single-commit diff or inclusive two-commit range diff (or switches to a submodule / parent repo in-place), `Ctrl+K` opens the Inject dialog to fix up the selected commit with selected dirty files (blocked for commits already on a remote), `Ctrl+G` opens the built-in Amend Commit Message editor (`Ctrl+Enter` to apply, `Alt+E` or button to open in the configured external editor and auto-reload saved changes, discard confirmation when closing with unsaved edits; blocked for commits already on a remote), `Escape` clears the base commit or closes modals, and `Ctrl+R` / `F5` refreshes the log. Preview pane height is persisted automatically in settings.
- **Android `repo` workspace**: `Up`/`Down`/`PageUp`/`PageDown`/`Home`/`End` navigate projects, `Enter` or double-click opens the selected project's Git commit log in a new tab (`Shift+Enter` or `Shift`+double-click opens it in a deferred background tab), `Ctrl+F` focuses the path/branch filter box, `Ctrl+R` / `F5` rescans all projects, `F10` / right-click opens the project context menu (including **Open Local Changes Diff** for dirty projects and copy-path actions), and `Escape` cancels a running scan or clears status/filter.
- **Directory and Git trees**: `Up`/`Down`/`PageUp`/`PageDown`/`Home`/`End` navigate rows, `Shift+Click` / `Ctrl+Click` / `Ctrl+Shift+Click`, `Shift+Up`/`Down`/`PageUp`/`PageDown`/`Home`/`End`, `Ctrl+Up`/`Down`/`Home`/`End` + `Ctrl+Space`, and `Ctrl+A` multi-select files (skipping directories), `Alt+Up` / `Ctrl+E` and `Alt+Down` / `Ctrl+D` step between changes (`Left`/`Right` collapse/expand focused directories), `Ctrl+F` focuses the filter text box; double-click or `Enter` toggles directories, opens a single selected file diff, or opens multiple selected files in deferred background tabs (`Shift+Enter` or context menu **Open in Background** opens one or more files in background tabs without reading files or computing diffs until first activation); in folder comparisons, `Alt+Left` copies right → left, `Alt+Right` copies left → right (confirming before overwrite), and `Delete` (or `Alt+Delete`) deletes selected entries (with confirmation for Left / Right / Both); in Git tree views comparing against the working tree, `Alt+Right` reverts selected file(s)/folder (index + working tree for commit diffs, or working tree for unstaged index diffs) and `Delete` / `Alt+Delete` deletes selected working-tree file(s) (with Yes/No confirmation defaulting to No; also available via right-click context menu alongside multi-file copy-path, external-editor, and system-default **Open Directory** / **Open Left/Right Directory** actions).

## Syntax Highlighting

No external syntax files are required. `syntect` (with pure-Rust `regex-fancy`) and `two-face` (`syntect-fancy`) embed `bat`'s extended Sublime Text grammar set (including TypeScript/TSX, TOML, Kotlin, Protobuf, Dockerfile, and more), along with an embedded Android Blueprint (`Android.bp` / `*.bp`, adapted from `google/sublime-text-android-syntax`, Apache-2.0) grammar and `syntect`'s built-in syntax themes paired with each pre-made `contra` theme directly in the binary.

## Project Layout

- `build.rs` — Embeds the built Git commit hash and dirty state (supporting both local Git worktrees and `cargo install --git` checkouts).
- `src/main.rs` — CLI parsing (`clap`), Linux X11/Wayland & WSLg software-GL startup selection, and `eframe` bootstrap.
- `src/detach.rs` — Terminal detachment (`setsid` + readiness-pipe startup handoff on Unix; detached process creation on Windows) when `--wait` is not specified.
- `src/self_update/` — Build commit metadata, self-update (`--update`) via `cargo install --git ... --locked` (`exec` on Unix; rename-and-wait with Ctrl+C restore on Windows), version availability checks (`--check-update` and cached 24h background `git ls-remote` checks), and cancellable streaming in-app updater.
- `src/dpi.rs` — Wayland GNOME `text-scaling-factor` DPI detection (`gsettings` with `xdg-desktop-portal` fallback) so high-DPI text scaling applies consistently alongside X11's `Xft.dpi`.
- `src/app/` — Tab management, Settings & theme/font wiring, DPI-aware zoom shortcuts, and close/quit dialogs (`mod.rs`), custom Wayland/WSLg borderless titlebar (`titlebar.rs`), launcher tab (`launcher.rs`), and `LaunchTarget`/pane-spec builders (`launch.rs`).
- `src/text_buf.rs` — `ropey` wrapper (`cr_lines`), probing/loading, atomic saving, undo/redo history, and wrapping text search.
- `src/diff_engine.rs` — `imara-diff` line diffing, 3-way conflict detection/cluster counting, background worker, scroll mapping, and inline token diffing.
- `src/move_detect.rs` — Post-diff exact, indent-insensitive, and fuzzy move detection with chunk splitting.
- `src/syntax.rs` — Lazy checkpointed `syntect` highlighting cache and custom filetype mappings.
- `src/editor_pane/` — Custom virtualized monospace editor widget with IME support (`mod.rs`), Fenwick-indexed wrap layout (`wrap_layout.rs`), and windowed line/segment layout & caching (`line_layout.rs`).
- `src/external_editor.rs` — System default (`xdg-open`/`open`) and custom `$VISUAL`/`$EDITOR` launcher with `{file}`/`{line}` placeholders.
- `src/filters.rs` — Shell-glob/brace filename filters for directory comparison and regex/capture-group text filters for file comparison.
- `src/fonts.rs` — Async system font discovery (`fc-list`), CJK fallback probing (`fc-match`), `egui` font family installation for editor, tree views, and UI chrome with `(path, index)` deduplication, and UI text-style scaling.
- `src/icon.rs` — Embedded PNG app icon decoding, GPU texture caching, and Wayland/Freedesktop `APP_ID` (`assets/contra.svg`, `assets/contra.png`, `assets/contra.desktop`).
- `src/diff_view/` — Shared 2- and 3-way diff view and scroll-lock synchronization (`mod.rs`), async pane/LFS loader (`loader.rs`), diff presentation & conflict navigation (`presentation.rs`), cubic Bezier link map & outer diffmaps (`link_map.rs`), and toolbar/find/go-to-line/pane-header bars (`bars.rs`).
- `src/tree_list.rs` — Shared virtualized tree selection (`(path, is_dir)` identity), scroll rescaling, and change-stepping state.
- `src/dir_diff.rs` / `src/dir_view.rs` — Parallel 2-way directory scanner, background copy/delete workers, and virtualized tree UI.
- `src/git_vcs/` — Async cancellable `git` status/diff/blob helpers (`mod.rs`), `--git-diff` CLI parser (`cli.rs`), tree builder (`tree.rs`), porcelain/raw parsers (`parse.rs`), Git LFS pointer/cache/smudge & process-group cancellation (`lfs.rs`), and revert/delete actions (`actions.rs`).
- `src/vcs_view.rs` — Virtualized Git status/diff tree UI.
- `src/git_log.rs` / `src/git_log_view/` — Async streaming `git log` / submodule / bounded preview / rewrite workers (`git_log.rs`), commit log tab UI (`mod.rs`), ANSI SGR preview/row renderer (`ansi.rs`), and Amend/Inject/Mutation/SubmodulePicker modals (`modals.rs`).
- `src/repo_top.rs` / `src/repo_view.rs` — Android `repo` workspace discovery (`repo list -p`), multi-threaded project status & HEAD-vs-remote scanner, bounded ANSI preview worker (`repo_top.rs`), and virtualized project list UI (`repo_view.rs`).
- `src/settings.rs` / `src/settings_view.rs` — XDG JSON settings load/save (`$XDG_CONFIG_HOME/contra/settings.json`, fallback `~/.config/contra/settings.json`) and live 7-tab Settings dialog.
- `src/theme.rs` — Pre-made color themes and harmonized `egui` visuals.

## Platform & Backend Overrides

- On Linux, set `CONTRA_BACKEND=x11` or `CONTRA_BACKEND=wayland` to override the automatic backend choice (WSL defaults to X11 unless overridden).
- Set `CONTRA_ALT_DRAG=1` to enable AltSnap-style native `Alt+Left-drag` window move and `Alt+Right-drag` 3×3-grid window resize (useful on native Wayland / WSLg sessions where external X11 Alt-drag helpers cannot intercept Wayland clients).
- On borderless Wayland/WSLg sessions, `contra` renders a custom integrated titlebar with drag/resize edges and window controls.
- When no `/dev/dri` hardware GPU node is present (or on WSL without GPU passthrough), `contra` automatically sets `LIBGL_ALWAYS_SOFTWARE=1` so OpenGL initialization succeeds cleanly.

## Known Gaps & Limitations

- **Basic hand-rolled editing / accessibility**: Uses a custom `egui` monospace editor rather than a native toolkit text widget. Platform IME composition (`Preedit`/`Commit`) and CJK system fallback fonts are supported, but word-boundary soft wrap, multi-cursor, grapheme-cluster cursor stepping, and OS screen-reader (`accesskit`) integration are not implemented.
- **2-way directory comparison only**: 3-way folder comparison and mixed `<file> <dir>` arguments are not supported.
- **Syntax coverage**: Uses `two-face`'s bundled `bat` grammar set (covering TypeScript/TSX, TOML, Kotlin, Protobuf, and many other languages out of the box), and custom filename-to-syntax mappings can be configured in `Settings -> Supported filetypes` or overridden per pane. Loading arbitrary external `.sublime-syntax` files at runtime is not implemented.
- **Huge single lines**: Syntax highlighting (4 KiB) and inline diffs (16 KiB) are capped, and wrapped mode slices only visible segments for tab-free lines, but unwrapped multi-megabyte single lines (e.g., minified assets) are still shaped without horizontal truncation, and double-click word selection materializes the line into `Vec<char>`.
- **Directory scaling edges**: Copy and delete run on background threads, but clicking to expand a very large single-sided directory still loads its direct children synchronously on the UI thread.
- **Git integration edges**:
  - `git status --porcelain=v1 -z -uall` expands large untracked directories (scans can be cancelled via `Escape` or closing the tab).
  - Non-Git VCS backends and interactive hunk staging are not implemented.
- **Meld CLI parity**: Flags such as `--newtab`, `--auto-compare`, `--auto-merge`, `--comparison-file`, and `--diff` are not implemented.
- **Runtime GUI verification**: Verified with `cargo test --locked --all-targets` (including headless `egui` UI tests), `cargo clippy --locked --all-targets -- -D warnings`, `cargo build --release`, and `contra --help`; interactive desktop rendering and scrolling should still be exercised manually across X11/Wayland setups.

## Settings

Open the **Settings** dialog from the top-right tab bar (organized into 7 tabs):
- **UI**: Pre-made themes (`Dark`, `Light`, `Ocean Light`, `Solarized Dark`, `Solarized Light`, `Eighties Dark`, `Mocha Dark`, `High Contrast Dark`), configurable diff highlight color strength (`Subtle`, `Medium`, `Strong`), and separate font families and sizes (`8–32 pt`) for the **Editor** (monospace), **Tree view** (directory diff and Git status lists), and **UI** (tabs, toolbars, buttons, dialogs) with live previews. Theme, diff color strength, editor font, font size, and syntax highlighting are also selectable from an expandable `UI` toolbar in the diff view.
- **Editor**: Line numbers on/off (default on), highlight current line (default on), syntax highlighting on/off (default on), show whitespace (`·` for spaces, `→` for tabs; default off), hard line wrapping on/off (default off) with dynamic "Wrap at window width" or configurable fixed wrap width (`10–1000` cols, default `100` — also selectable from the main diff toolbar), tab width (`1–32`, default `8`), insert spaces instead of tabs (default on), and external editor configuration ("Use default system editor" via `xdg-open`, or custom GUI command defaulting to `$VISUAL` / `$EDITOR` with optional `{file}`/`{line}` placeholders, falling back to the system default opener if only a terminal editor is set). Files can be opened externally from each pane header's `Ext` button or the diff toolbar's `Open External` menu.
- **File Filters**: Configurable Meld-style shell wildcard + brace-expansion filename filter list (`Backups`, `OS-specific metadata`, `Version Control`, `Binaries`, `Media`) applied to directory comparisons and toggleable live from the directory toolbar's `Filters` menu.
- **Text Filters**: 6 whitespace-ignore modes (`Don't ignore whitespace`, `Ignore trailing whitespace`, `Ignore leading whitespace`, `Ignore leading & trailing whitespace`, `Ignore whitespace changes`, `Ignore all whitespace` — also selectable per tab from the diff toolbar), blank-line change trimming ("Trim blank line differences from the start and end of changes"), and configurable regex text filters with Meld-style capture-group replacement (`CVS/SVN keywords`, `C++ comment`, `C comment`, `All whitespace`, `Leading whitespace`, `Trailing whitespace`, `Script comment`).
- **Supported filetypes**: Searchable list of built-in syntaxes and configurable custom filename/glob-to-syntax mappings (persisted in `settings.json`).
- **Shortcuts**: Searchable reference list of all keyboard shortcuts (including File Diff, Directory/Git Trees, and Git Commit Log).
- **About**: Application version/commit/build profile, automatic & manual update availability checks (`git ls-remote`, cached for 24 hours) with an in-app `Update now` progress runner, license, repository link, platform info, settings file path, and core crate credits.

Preferences are stored automatically at `$XDG_CONFIG_HOME/contra/settings.json` (falling back to `~/.config/contra/settings.json`).

