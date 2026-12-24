# Contra Multi-Window Support Code Review

- **Date**: 2026-12-24 14:55:16
- **Topic**: contra
- **Tags**: contra, multi-window, eframe, winit, egui, glutin, code-review
- **Source**: Current Session Q&A

## Executive Summary

This report documents a thorough code review of the tentative multi-window implementation on the `multi-window` branch of `contra` (commits `465e68d`..`62299df` on top of `main` at `d2abce2`, touching 28 files with +1,878 / -358 lines). The implementation builds cleanly and passes all 419 unit tests (`cargo test`) and `cargo clippy --all-targets` with zero warnings.

Architecturally, the design is clean and well-tested: per-tab `RepaintNotifier` handles cleanly redirect background worker wakeups across windows, process-wide tab IDs and font generations prevent widget ID collisions and stale `egui::Galley` font-atlas caches, and an inbox-based `WindowHub` decouples windows without re-entrant borrows. However, auditing the branch alongside `eframe 0.33.3`, `egui_glow 0.33.3`, `glutin 0.32.3`, and `winit 0.30.13` internals uncovered **2 high-severity bugs/platform hazards**, **5 medium-severity bugs**, and several lower-severity edge cases—most notably a Windows/macOS app icon regression, a `winit::run_app_on_demand` contract violation (with a Windows Frame-0 tab-loss path), lockstep cross-window repainting via `UserEvent::RequestRepaint` broadcasts, bypassed monitor-size clamping, and subtle font/settings synchronization races.

## Key Concepts & Background

### Branch Commit Breakdown

The `multi-window` branch is structured as three incremental commits:

1. **`465e68d` — Let each tab own the notifier that wakes its window**
   - Introduces `RepaintNotifier` (`Arc<Mutex<RepaintNotifierState>>`) in `src/main.rs` so background workers wake whichever `egui::Context` currently owns their tab, rather than holding a fixed `egui::Context` clone.
   - Separates `StartupPrefetch` notifiers into window-scoped (`notifier`), tab-scoped (`tab_notifier`), and process-wide (`update_notifier`).
   - Makes tab IDs (`alloc_tab_id`) and font generations (`next_font_generation`) globally unique across the process via `AtomicU64`.
   - Verified across all tab views (`FileDiffTab`, `DirDiffTab`, `GitVcsTab`, `GitLogTab`, `RepoTopTab`): all background threads use `RepaintNotifier`, and all cached `Galley` layouts (`src/editor_pane/line_layout.rs`, `src/git_log_view/ansi.rs`) include `font_generation` in their cache keys. App icon textures (`src/icon.rs`) are cached per `egui::Context`.

2. **`b7bbf57` — Run windows on contra's own event loop**
   - Replaces `eframe::run_native` (which ties process lifetime to one root window) with a custom `winit` `ApplicationHandler<UserEvent>` dispatcher in `src/event_loop.rs`.
   - Pre-creates `MAX_WINDOWS = 256` idle `EframeWinitApplication` instances before entering the event loop (because `eframe::create_native` requires `&EventLoop<UserEvent>`), tracks per-window `ControlFlow`, and installs a global `log::Log` (`EframeErrorLog`) to recover fatal `eframe` error strings.

3. **`62299df` — Let tabs move between windows**
   - Adds `WindowHub` and `WindowHandle` in `src/app/windows.rs` to coordinate tab transfers, window creation requests, diff-based `SettingsChange` broadcasting, and a shared `Rc<RefCell<UpdateManager>>`.
   - Extends `src/app/tab_bar.rs` with drag-away-from-strip detaching (`DRAG_STRAY_TOLERANCE = 48.0`) and tab context menu entries (**Move to new window**, **Move to window "..."**).
   - Ensures tabs waiting in a failed or early-closing window's inbox are automatically returned to their origin window in `WindowHandle::drop`.

### Summary of Review Findings

| # | Severity | Area | Summary |
|---|----------|------|---------|
| 1 | **High** | `src/event_loop.rs` | Windows & macOS lose `contra`'s app icon and revert to egui's default icon. |
| 2 | **High** | `src/event_loop.rs` | `Outcome::WindowNotOpened` re-enters `winit::run_app_on_demand` with live windows (unsupported by `winit`) and can lose a moved tab on Windows Frame-0 failures. |
| 3 | **Medium** | `src/event_loop.rs` | Broadcasting `UserEvent::RequestRepaint` causes open windows to lockstep-repaint once pass counters align. |
| 4 | **Medium** | `src/event_loop.rs`, `src/app/windows.rs` | Constructing the `ViewportBuilder` inside `window_builder` bypasses `eframe`'s `clamp_size_to_monitor_size` safeguard. |
| 5 | **Medium** | `src/app/mod.rs`, `src/app/windows.rs` | `accept_font_differences()` silently swallows local font changes on any frame that also receives a `SettingsChange`; other windows also synchronously run `fc-match` and re-read font files. |
| 6 | **Medium** | `src/app/windows.rs` | `new_for_moved_tab` mischecks `fonts_loading`, triggers redundant startup font blanking, and clobbers `app.font_state` after `poll_startup_fonts`. |
| 7 | **Medium** | `src/app/windows.rs`, `src/app/mod.rs` | `detach_tab` copies uncommitted deferred `self.settings` (can diverge permanently); `on_exit` persists settings without publishing them to surviving windows. |
| 8 | **Low** | `src/app/mod.rs` | Accepted native close (`X` / `Ctrl+Q`) does not set `allow_close = true` or `window.set_closing()`. |
| 9 | **Low** | `src/self_update/mod.rs`, `src/app/windows.rs` | Updater start/cancel actions do not repaint sibling windows immediately; `WindowHandle::drop` does not prefer `!w.closing` when redirecting update notifications. |
| 10 | **Low** | `src/event_loop.rs` | `eframe`'s `GlowWinitApp::save_and_destroy()` calls `painter.destroy()` without binding its GL context first (currently safe by coincidence; critical invariant to document). |
| 11 | **Low** | `src/event_loop.rs`, `src/app/tab_bar.rs`, `src/app/mod.rs` | Fragile log-prefix scraping, Wayland upward/leftward drag-out `PointerGone` freeze, unbounded/duplicate window menu labels, unrecycled `MAX_WINDOWS` cap, and 1-frame theme flash on secondary windows. |

## Deep Dive & Technical Details

### 1. [High] Windows & macOS App Icon Regression (`eframe` `AppTitleIconSetter`)

- **Locations**: `src/event_loop.rs:78-100` (`spare_app`), `eframe 0.33.3` `src/native/epi_integration.rs:193-204` and `src/native/app_icon.rs:64-78`.
- **Root Cause**:
  `spare_app` configures `eframe::NativeOptions` with a default `ViewportBuilder` (`icon: None`) and only injects `r.viewport` inside `options.window_builder`:
  ```rust
  let options = eframe::NativeOptions {
      window_builder: Some(Box::new(move |default| {
          let request = for_viewport.borrow();
          request.as_ref().map_or(default, |r| r.viewport.clone())
      })),
      ..Default::default()
  };
  ```
  Inside `eframe`, `EpiIntegration::new` reads `native_options.viewport.icon`—**not** the `ViewportBuilder` returned by `window_builder`:
  ```rust
  let icon = native_options
      .viewport
      .icon
      .clone()
      .unwrap_or_else(|| std::sync::Arc::new(load_default_egui_icon()));
  ```
  On the first frame, `AppTitleIconSetter::update()` runs on macOS (`set_title_and_icon_mac`) and Windows (`set_app_icon_windows` via `WM_SETICON` for `ICON_BIG` and `ICON_SMALL`), overwriting the macOS Dock icon and Windows taskbar/titlebar icon with egui's default icon.

### 2. [High] Re-entering `winit::run_app_on_demand` with Live Windows & Windows Frame-0 Tab Loss

- **Locations**: `src/event_loop.rs:53-70`, `src/event_loop.rs:172-185`, `winit 0.30.13` `src/platform/run_on_demand.rs:41`, `eframe 0.33.3` `src/native/run.rs:90-97`.
- **Root Cause (winit contract)**:
  When opening a secondary window fails in `app.resumed(event_loop)`, `eframe`'s `WinitAppWrapper::handle_event_result` unconditionally calls `event_loop.exit()`. `event_loop::run()` catches `Outcome::WindowNotOpened` and loops back into `event_loop.run_app_on_demand(&mut dispatcher)` while existing `AppWindow`s remain alive.
  - `winit`'s `EventLoopExtRunOnDemand` explicitly documents: *"No `Window` state can be carried between separate runs of the event loop"* and *"This API is not designed to run an event loop in bursts that you can exit from and return to while maintaining the full state of your application."*
  - Platform impact: on Windows `runner.loop_destroyed()` and `runner.reset_runner()` execute on exit; on macOS `internal_exit()` runs and re-entry re-dispatches init events; on all platforms `Dispatcher::resumed` re-invokes `resumed()` on every already-open window.
- **Root Cause (Windows tab loss)**:
  On `cfg!(target_os = "windows")`, `WinitAppWrapper::handle_event_result` synchronously executes `run_ui_and_paint` inside `app.resumed(event_loop)` when `EventResult::RepaintNow` is returned. That Frame-0 pass executes `ContraApp::update_ui` -> `receive_tabs`, moving the detached tab out of `WindowRecord.tabs` into `ContraApp.tabs`. If Frame 0 subsequently fails (e.g., `swap_buffers` error), `app` is dropped with `ContraApp.tabs` still holding the tab; `WindowHandle::drop` sees an empty `record.tabs` and fails to return the tab to its origin window, permanently losing any unsaved edits.

### 3. [Medium] Lockstep Repainting from `UserEvent::RequestRepaint` Broadcasts

- **Locations**: `src/event_loop.rs:201-215`, `eframe 0.33.3` `src/native/run.rs:253-273`.
- **Root Cause**:
  `Dispatcher::user_event` clones and broadcasts every `UserEvent::RequestRepaint { viewport_id, when, cumulative_pass_nr }` to all windows. Because every `EframeWinitApplication` uses `ViewportId::ROOT` for its window, `WinitAppWrapper::user_event` only filters stale requests via:
  ```rust
  if current_pass_nr == cumulative_pass_nr || current_pass_nr == cumulative_pass_nr + 1 {
      // schedules repaint
  }
  ```
  Once any two open windows reach the same `cumulative_pass_nr` (which occurs naturally as a newer window catches up through normal input), every repaint requested by Window A—cursor blink, smooth scrolling, typing, background scan progress—also matches Window B and forces Window B to repaint. Both increment their pass counters together and remain locked in step indefinitely, wasting CPU/GPU/battery.
- **Related note**: `Dispatcher::window_event` (`src/event_loop.rs:217-219`) also clones and broadcasts every `WindowEvent` to every window (`O(N)` per mouse move/keystroke) rather than routing by `WindowId`.

### 4. [Medium] Bypassed `clamp_size_to_monitor_size` Safeguard

- **Locations**: `src/event_loop.rs:83-90`, `src/app/windows.rs:260-276`, `eframe 0.33.3` `src/native/epi_integration.rs:51-62, 85-88`.
- **Root Cause**:
  `eframe`'s `epi_integration::viewport_builder` clamps `native_options.viewport.inner_size` to `largest_monitor_point_size(...)` *before* calling `native_options.window_builder`. Because `spare_app` leaves `options.viewport.inner_size` as `None` and swaps in `r.viewport` inside `window_builder`, monitor clamping never runs. As `eframe` notes, opening a window larger than the display (e.g., after moving from a 4K external monitor to a smaller laptop screen) can crash on some Linux configurations or produce an invisible window on Windows.

### 5. [Medium] `accept_font_differences()` Swallows Concurrent Local Font Changes

- **Locations**: `src/app/mod.rs:1986-1991`, `src/app/windows.rs:449-455`.
- **Root Cause**:
  ```rust
  self.sync_font_slot(ctx, FontSlot::Editor, &prefs_before.font_family);
  self.sync_font_slot(ctx, FontSlot::Tree, &prefs_before.tree_font_family);
  self.sync_font_slot(ctx, FontSlot::Ui, &prefs_before.ui_font_family);
  if received_settings {
      self.accept_font_differences();
  }
  ```
  `accept_font_differences()` unconditionally copies `self.settings.font_family(slot)` into both `self.shared_settings` and `self.saved_settings` for all three slots whenever `received_settings` is `true`—even if the incoming `SettingsChange` was for an unrelated setting (such as `wrap_lines`). If the user changes a font in Window B on the same frame an unrelated `SettingsChange` arrives from Window A, Window B's font baseline is overwritten to match `self.settings`; `publish_settings()` and `persist_settings()` then see no diff, so the font change is neither broadcast to other windows nor persisted to `settings.json`.
- **Performance / Consistency Side Effect**: When Window A changes a font, every other window calls `sync_font_slot` with `self.font_catalog.fonts_for(slot)`—which is `None` if Settings has never been opened in that window—triggering a synchronous `fc-match` subprocess and disk font read on each window's UI thread.

### 6. [Medium] `new_for_moved_tab` Startup Font Handling and Clobbered `font_state`

- **Locations**: `src/app/windows.rs:322-369`, `src/app/mod.rs:344-347, 397`.
- **Root Causes**:
  1. `inherited.fonts_loading` is set from `self.startup_fonts_rx.is_some()`. That channel remains open after `StartupFontEvent::Slots` has completed while the background CJK fallback font (`StartupFontEvent::Fallback`) is still probing. `new_for_moved_tab` then spawns a fresh `spawn_startup_font_load`, which sets `awaiting_startup_fonts = true` in `new_in_window` and blanks out text (`show_startup_loading_frame`) even though `inherited.font_state` already holds the loaded custom fonts.
  2. `new_in_window` invokes `app.poll_startup_fonts(ctx, true)` (which can already receive faces into `app.font_state`), and `new_for_moved_tab` then executes `app.font_state = inherited.font_state;` at line 366, clobbering anything just received.
  3. Passing `LaunchTarget::Empty` and immediately clearing `app.tabs` leaves `app.last_window_title = "contra"`, causing a redundant Frame-0 `ViewportCommand::Title` and extra repaint.

### 7. [Medium] Uncommitted Deferred Settings on Detach & Unpublished Settings on Exit

- **Locations**: `src/app/windows.rs:322-327`, `src/app/mod.rs:2069-2073`.
- **Root Causes**:
  1. Because the Settings dialog is a non-modal floating window, the tab bar stays enabled while a user edits a text filter, file filter, or filetype mapping (`dialog_status.defer_persist == true`). `detach_tab` clones `self.settings` into Window B as its initial `settings`, `saved_settings`, and `shared_settings`. If the user subsequently reverts their in-progress edit in Window A back to `shared_settings`, Window A never publishes a diff, leaving Window B permanently stuck with the uncommitted edit.
  2. `ContraApp::on_exit` calls `self.persist_settings()` when `prefs_dirty || window_size_dirty || tab_bar_width_dirty`, but never calls `self.publish_settings()` beforehand. Closing a window with a pending deferred edit or tab-bar width resize writes the change to disk without notifying remaining open windows.

### 8. [Low] Native Close (`X` / `Ctrl+Q`) Omits `allow_close` and `window.set_closing()`

- **Locations**: `src/app/mod.rs:1817-1831`, `src/app/mod.rs:1241-1246`.
- **Root Cause**: When `close_requested()` is accepted (neither cancelled by an update, active mutation, nor unsaved edits), `update_ui` leaves `self.allow_close == false` and never calls `self.window.set_closing()`. The rest of `update_ui` on that final frame continues running shortcuts, tab-bar actions, and pane logic on a window `eframe` is about to destroy at the end of the pass.

### 9. [Low] Shared `UpdateManager` UI Sync & Redirect Target Selection

- **Locations**: `src/self_update/mod.rs:305-343`, `src/app/windows.rs:242-253`.
- **Root Cause**: `start_manual_check`, `start_in_app_update`, and `cancel_in_app_update` only call `ctx.request_repaint()` on the initiating window (or nothing for `cancel_in_app_update`), not `hub.request_repaint()`, so sibling windows' tab-bar badges and About dialogs lag until the next worker event. Additionally, `WindowHandle::drop` selects the first window with `w.ctx.is_some()` without preferring `!w.closing`.

### 10. [Low / Architectural Invariant] OpenGL Context Safety in `eframe`'s `save_and_destroy`

- **Locations**: `src/event_loop.rs:140-154`, `eframe 0.33.3` `src/native/glow_integration.rs:409-419`, `egui_glow 0.33.3` `src/painter.rs:697-722`.
- **Mechanism**: Each `GlowWinitApp` owns its own unshared OpenGL context, where GL object IDs (shader programs, VBOs, textures) start at `1, 2, ...` independently in each context. `GlowWinitApp::save_and_destroy()` calls `running.painter.borrow_mut().destroy()` (`glDeleteProgram`, `glDeleteTextures`, `glDeleteBuffers`) **without** calling `change_gl_context` first.
- **Why it is safe today—and fragile tomorrow**: Normal single-window closes trigger `EventResult::CloseRequested` directly from that window's own `run_ui_and_paint()`, which just bound its GL context before swapping buffers; and during `Dispatcher::exiting()`, all windows are shutting down anyway. However, if any future code path ever invokes `save_and_destroy()` while *another* window's GL context is bound to the thread, `destroy_gl()` will delete live shaders, buffers, and font atlas textures out of the surviving window's context.

### 11. [Low] Fragility & UX Polish Items

- **Log-prefix error scraping (`src/event_loop.rs:261`)**: Matching `"Exiting because of error: "` in `eframe` logs works for `eframe 0.33.3` (`run.rs:146`) but will silently degrade to `"unknown eframe error"` if `eframe` rewords the log message.
- **Wayland drag-to-detach (`src/app/tab_bar.rs:483-485, 640-647`)**: Dragging a tab into the window body (>48px away from the strip) detaches reliably on all platforms. However, dragging a horizontal tab straight *up* out of the window (or a vertical tab straight *left*) on Wayland triggers `PointerGone` while `drag.pointer` stays frozen near the strip edge, so `is_near_strip` remains `true` and it reorders instead of detaching.
- **Context menu labels (`src/app/windows.rs:473-482`, `src/app/tab_bar.rs:417-421`)**: Long tab titles (e.g., 3-way diffs) are not truncated in `"Move to window \"...\""`, and multiple windows with the same active tab title (e.g., `"New Comparison"`) appear identically.
- **Lifetime window cap (`src/event_loop.rs:23`)**: `MAX_WINDOWS = 256` counts total windows ever opened (slots are never recycled) and silently hides detach options once exhausted.
- **1-frame theme flash (`src/app/mod.rs:1833-1849`)**: `palette` is computed before `receive_settings(ctx)`, so a secondary window paints one frame with the old palette before repainting with the new one.

## Practical Examples & Usage

### Fix 1 & 4: Preserve App Icon and Monitor Size Clamping in `spare_app` / `open_requested_windows`

Set static shared viewport fields directly on `options.viewport` so `EpiIntegration::new` sees `contra`'s real icon on Windows and macOS, and clamp `inner_size` against `event_loop.available_monitors()` before calling `app.resumed(event_loop)`:

```rust
fn spare_app(
    app_id: &str,
    opening: &Opening,
    event_loop: &EventLoop<UserEvent>,
) -> EframeWinitApplication<'static> {
    let for_viewport = Rc::clone(opening);
    let for_contents = Rc::clone(opening);
    let mut base_viewport = egui::ViewportBuilder::default().with_app_id(app_id);
    if let Some(icon) = crate::icon::window_icon() {
        base_viewport = base_viewport.with_icon(icon);
    }
    let options = eframe::NativeOptions {
        viewport: base_viewport,
        window_builder: Some(Box::new(move |default| {
            let request = for_viewport.borrow();
            request.as_ref().map_or(default, |r| r.viewport.clone())
        })),
        ..Default::default()
    };
    // ...
}
```

And in `open_requested_windows`, clamp `request.viewport.inner_size` to the largest available monitor's logical size (at zoom factor 1.0) before storing it in `self.opening`.

### Fix 3: Targeted `UserEvent::RequestRepaint` Routing (Eliminating Lockstep Repaints)

Because `eframe` installs its `request_repaint_callback` before invoking `app_creator`, `spare_app` can override the callback per window to tag each repaint with its `WindowHub` window ID:

```rust
struct TargetedRepaint {
    window_id: u64,
    viewport_id: egui::ViewportId,
    when: std::time::Instant,
    cumulative_pass_nr: u64,
}

// Inside app_creator (after `eframe` installed its own callback):
let pending = Arc::clone(&repaint_queue);
let proxy = event_loop_proxy.clone();
cc.egui_ctx.set_request_repaint_callback(move |info| {
    let when = std::time::Instant::now() + info.delay;
    pending.lock().unwrap_or_else(|e| e.into_inner()).push(TargetedRepaint {
        window_id,
        viewport_id: info.viewport_id,
        when,
        cumulative_pass_nr: info.current_cumulative_pass_nr,
    });
    // Wake the event loop; Dispatcher::user_event drains `pending` and routes each
    // repaint only to the matching `AppWindow`.
    let _ = proxy.send_event(UserEvent::RequestRepaint {
        viewport_id: info.viewport_id,
        when,
        cumulative_pass_nr: info.current_cumulative_pass_nr,
    });
});
```

In `Dispatcher::user_event`, drain `repaint_queue` and dispatch each `TargetedRepaint` exclusively to the `AppWindow` with matching `id`, eliminating cross-window lockstep repaints.

### Fix 5: Share Loaded Font Faces in `SettingsChange`

Instead of forcing every sibling window to re-resolve font names via `fc-match` and re-read `.ttf`/`.otf` files (and working around failures with `accept_font_differences()`), carry the already-validated `FontState` (or per-slot `Option<LoadedFontFace>`, which wraps an `Arc<FontData>`) alongside `SettingsChange`:

```rust
struct SettingsChange {
    before: Rc<Settings>,
    after: Rc<Settings>,
    whitespace_for_open_tabs: Option<WhitespaceMode>,
    /// Pre-validated font faces for any font slot changed between `before` and `after`.
    font_faces: [Option<Option<LoadedFontFace>>; 3],
}
```

Sibling windows simply install the shared `Arc<FontData>` via `self.font_state.set_slot_face(slot, face)` + `self.font_state.install(ctx)` + `self.font_generation = next_font_generation()`, eliminating disk I/O, `fc-match` blocking, inconsistent cross-window font failures, and `accept_font_differences()` altogether.

### Fix 6 & 7: Clean Inherited State on Detach & Publish on Exit

- In `detach_tab`: inherit `self.shared_settings` (overriding only `window_size = self.settings.window_size`) so uncommitted deferred Settings edits never leak into the new window, and only set `fonts_loading` based on what is still missing (`awaiting_startup_fonts` vs fallback-only), avoiding clobbering `app.font_state` after `poll_startup_fonts`.
- In `ContraApp::on_exit`:
  ```rust
  fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
      if self.prefs_dirty || self.tab_bar_width_dirty {
          self.publish_settings();
      }
      if self.prefs_dirty || self.window_size_dirty || self.tab_bar_width_dirty {
          self.persist_settings();
      }
  }
  ```
- In `ContraApp::update_ui` (`close_requested` accepted branch): set `self.allow_close = true; self.window.set_closing();` so native close matches `close_window()`.

## Common Pitfalls & Best Practices

1. **Always check `eframe` internals when bypassing `run_native`**:
   - `EpiIntegration::new` reads `native_options.viewport` directly for `icon`, `app_id`, and monitor-size clamping before `window_builder` runs.
   - `GlowWinitApp::save_and_destroy` destroys GL objects without re-binding its GL context; keep all window destructions paired with that window's own `run_ui_and_paint` frame (or full-process exit).
   - `GlowWinitApp::init_run_state` sets a process-global `egui::Context::set_immediate_viewport_renderer`; avoid using `show_viewport_immediate` with multiple `EframeWinitApplication` instances.
2. **Respect `winit::run_app_on_demand` lifetime rules**:
   - Carrying live `winit::window::Window` handles across `run_app_on_demand` re-entries is explicitly unsupported by `winit`. Prefer preventing `eframe` from calling `event_loop.exit()` on non-fatal window creation errors (or accepting that `EframeWinitApplication` cannot isolate creation errors cleanly without owning the `egui_glow` / `egui_winit` loop directly).
3. **Checklist for moving any stateful `Tab` across `egui::Context`s**:
   - Background workers must wake via a redirectable `RepaintNotifier`, never a cloned `egui::Context`.
   - Cached `egui::Galley` instances must include a process-unique `font_generation` in their cache key so they are rebuilt against the new window's font atlas.
   - GPU `TextureHandle`s must be cached per `egui::Context` (never stored inside a `Tab`).
   - Tab widget IDs must be process-unique (`AtomicU64`) to prevent ID collisions when tabs from different windows meet.
4. **Settings synchronization across windows**:
   - Keep `shared_settings` strictly as the committed cross-window baseline; never snapshot uncommitted deferred edits into a newly spawned window.
   - Recompute derived per-frame visuals (`Palette`) *after* `receive_settings` so secondary windows update on the very first frame.

## Q&A / Key Insights

**Q: Does every tab's background worker and text/texture cache migrate safely across windows in this branch?**
Yes. Every tab type (`FileDiffTab`, `DirDiffTab`, `GitVcsTab`, `GitLogTab`, `RepoTopTab`) owns a `RepaintNotifier` whose target `egui::Context` is swapped in `receive_tabs`. All cached `Galley`s (`editor_pane/line_layout.rs` and `git_log_view/ansi.rs`) include `font_generation` (globally unique via `AtomicU64`), and the embedded app icon texture (`src/icon.rs`) is cached in `ctx.data` per `egui::Context`.

**Q: Is running multiple `GlowWinitApp` instances on one thread safe with OpenGL / `glutin`?**
Mostly, with one critical caveat. During normal rendering, `eframe`'s `change_gl_context` checks `gl_surface.is_current(ctx)` (false when another window's surface is bound), calls `make_not_current()`, and binds the target window's context and surface; `glutin` also handles `EGL_KHR_display_reference` properly on drop. However, `GlowWinitApp::save_and_destroy()` calls `egui_glow::Painter::destroy()` without calling `change_gl_context` first—this is only safe today because single-window closes execute right after that window's `run_ui_and_paint()`, where its GL context is already current.

**Q: Why do open windows repaint in lockstep when `UserEvent::RequestRepaint` is broadcast?**
Because `eframe` creates `UserEvent::RequestRepaint` with `ViewportId::ROOT` (identical across all windows) and deduplicates only via `cumulative_pass_nr` (`current == requested || current == requested + 1`). Once two windows have matching pass numbers, every repaint in one window passes the check in the other, advancing both pass counters together on every frame. Overriding `set_request_repaint_callback` to route through a window-ID-tagged queue solves this cleanly.

**Q: What happens on Windows if opening a detached tab's new window fails on Frame 0?**
On Windows, `eframe` runs Frame 0 synchronously inside `resumed()` (`RepaintNow`), which calls `receive_tabs()` and drains the tab from `WindowRecord.tabs` into `ContraApp.tabs`. If Frame 0 then errors (e.g., `swap_buffers`), `open_requested_windows` drops `app` and `ContraApp.tabs` along with it; `WindowHandle::drop` finds `record.tabs` empty and cannot return the tab to its origin window.

## References & Further Reading

- **Contra multi-window implementation**:
  - [src/event_loop.rs](file:///home/omakoto/src/contra/src/event_loop.rs) — Multi-window `winit` `Dispatcher`, `spare_app`, `EframeErrorLog`
  - [src/app/windows.rs](file:///home/omakoto/src/contra/src/app/windows.rs) — `WindowHub`, `WindowHandle`, `detach_tab`, `send_tab`, `receive_tabs`, `receive_settings`, `publish_settings`
  - [src/app/mod.rs](file:///home/omakoto/src/contra/src/app/mod.rs) — `ContraApp::update_ui`, `on_exit`, font/settings synchronization, close handling
  - [src/app/tab_bar.rs](file:///home/omakoto/src/contra/src/app/tab_bar.rs) — Drag-away-from-strip detaching and window move context menu
  - [src/self_update/mod.rs](file:///home/omakoto/src/contra/src/self_update/mod.rs) — Shared `UpdateManager` with redirectable `RepaintNotifier`
  - [src/app/tests.rs](file:///home/omakoto/src/contra/src/app/tests.rs) — Multi-window unit test suite
- **Prior design notes in this repository's report archive**:
  - [2026-12-24-detachable-tabs-design-options.md](file:///home/omakoto/history/reports/contra/2026-12-24-detachable-tabs-design-options.md)
- **Upstream dependency internals audited (`eframe 0.33.3`, `egui_glow 0.33.3`, `glutin 0.32.3`, `winit 0.30.13`)**:
  - `eframe-0.33.3/src/native/run.rs` (`WinitAppWrapper::handle_event_result`, `user_event`, `exiting`)
  - `eframe-0.33.3/src/native/glow_integration.rs` (`GlowWinitApp`, `change_gl_context`, `save_and_destroy`)
  - `eframe-0.33.3/src/native/epi_integration.rs` (`viewport_builder`, `EpiIntegration::new`, `AppTitleIconSetter`)
  - `eframe-0.33.3/src/native/app_icon.rs` (`set_app_icon_windows`, `set_title_and_icon_mac`)
  - `egui_glow-0.33.3/src/painter.rs` (`Painter::destroy_gl`)
  - `winit-0.30.13/src/platform/run_on_demand.rs` (`EventLoopExtRunOnDemand` contract)
