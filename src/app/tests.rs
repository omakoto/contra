use std::path::Path;
use std::sync::Arc;

use crate::git_vcs::{repo_relative_path, GitDiffRequest, GitEntry, GitSide, GitStatusKind};
use crate::normalize_path;

use super::launch::format_window_title;
use super::launcher::LauncherMode;
use super::titlebar::{
    window_resize_direction, TITLEBAR_BUTTON_WIDTH, TITLEBAR_ICON_BUTTON_WIDTH,
    TITLEBAR_RESIZE_INSET,
};
use super::*;

#[test]
fn user_zoom_steps_relative_to_base_scale_without_dead_boundary_steps() {
    let base = 1.5;
    let zoomed_in = step_user_zoom(base, 1.0, USER_ZOOM_STEP);
    assert!((zoomed_in - 1.1).abs() < 1e-6);
    let zoomed_back = step_user_zoom(base, zoomed_in, -USER_ZOOM_STEP);
    assert!((zoomed_back - 1.0).abs() < 1e-6);

    let max_zoom = MAX_UI_ZOOM / base;
    let clamped_high = step_user_zoom(base, max_zoom, USER_ZOOM_STEP);
    assert!((clamped_high - max_zoom).abs() < 1e-6);
    let stepped_down = step_user_zoom(base, clamped_high, -USER_ZOOM_STEP);
    assert!(stepped_down < clamped_high);
    assert!((base * stepped_down) < MAX_UI_ZOOM);

    // At base_scale=1.0, zoom caps cleanly at [MIN_UI_ZOOM, MAX_UI_ZOOM] (0.1..=4.0).
    assert!((step_user_zoom(1.0, 0.2, -USER_ZOOM_STEP) - MIN_UI_ZOOM).abs() < 1e-6);
    assert!((step_user_zoom(1.0, MIN_UI_ZOOM, -USER_ZOOM_STEP) - MIN_UI_ZOOM).abs() < 1e-6);
    assert!((step_user_zoom(1.0, 3.9, USER_ZOOM_STEP) - MAX_UI_ZOOM).abs() < 1e-6);
    assert!((step_user_zoom(1.0, MAX_UI_ZOOM, USER_ZOOM_STEP) - MAX_UI_ZOOM).abs() < 1e-6);

    // Pressing zoom further into an already-saturated direction leaves an out-of-range
    // persisted zoom untouched, while stepping inward responds immediately with no dead step.
    assert_eq!(
        step_user_zoom(base, MAX_UI_ZOOM, USER_ZOOM_STEP).to_bits(),
        MAX_UI_ZOOM.to_bits()
    );
    assert_eq!(
        step_user_zoom(0.5, MIN_UI_ZOOM, -USER_ZOOM_STEP).to_bits(),
        MIN_UI_ZOOM.to_bits()
    );
    let stepped_from_overshoot = step_user_zoom(base, MAX_UI_ZOOM, -USER_ZOOM_STEP);
    assert!((base * stepped_from_overshoot) < MAX_UI_ZOOM);
}

#[test]
fn contra_app_initializes_zoom_factor_from_base_scale_and_persisted_zoom() {
    let ctx = egui::Context::default();
    let _app = ContraApp::new(&ctx, LaunchTarget::Empty, test_loaded_settings(), 1.5);
    assert_eq!(ctx.zoom_factor(), 1.5);
    assert!(!ctx.options(|o| o.zoom_with_keyboard));

    let ctx_saved = egui::Context::default();
    let mut loaded_saved = test_loaded_settings();
    loaded_saved.settings.ui_zoom = 1.2;
    let _app_saved = ContraApp::new(&ctx_saved, LaunchTarget::Empty, loaded_saved, 1.5);
    assert!((ctx_saved.zoom_factor() - 1.8).abs() < 1e-5);

    // Effective zoom is capped at MAX_UI_ZOOM even when base_scale * ui_zoom exceeds it.
    let ctx_capped = egui::Context::default();
    let mut loaded_capped = test_loaded_settings();
    loaded_capped.settings.ui_zoom = MAX_UI_ZOOM;
    let _app_capped = ContraApp::new(&ctx_capped, LaunchTarget::Empty, loaded_capped, 1.5);
    assert!((ctx_capped.zoom_factor() - MAX_UI_ZOOM).abs() < 1e-5);

    for invalid in [0.0, -1.0, f32::NAN, f32::INFINITY] {
        let ctx = egui::Context::default();
        let _app = ContraApp::new(&ctx, LaunchTarget::Empty, test_loaded_settings(), invalid);
        assert_eq!(ctx.zoom_factor(), 1.0);
    }
}

#[test]
fn zoom_shortcuts_scale_reset_and_mark_persisted_zoom_dirty() {
    let ctx = egui::Context::default();
    let mut app = ContraApp::new(&ctx, LaunchTarget::Empty, test_loaded_settings(), 1.5);

    let send_ctrl_key = |ctx: &egui::Context, app: &mut ContraApp, key: Key| {
        let input = egui::RawInput {
            events: vec![egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::COMMAND,
            }],
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| {
            app.handle_zoom_shortcuts(ctx);
        });
        // Run one follow-up pass so Context::begin_pass applies queued set_zoom_factor.
        let _ = ctx.run(egui::RawInput::default(), |_| {});
    };

    send_ctrl_key(&ctx, &mut app, Key::Equals);
    assert!((ctx.zoom_factor() - 1.65).abs() < 1e-5);
    assert!((app.settings.ui_zoom - 1.1).abs() < 1e-6);
    assert!(app.prefs_dirty);

    app.prefs_dirty = false;
    send_ctrl_key(&ctx, &mut app, Key::Minus);
    assert!((ctx.zoom_factor() - 1.5).abs() < 1e-5);
    assert!((app.settings.ui_zoom - 1.0).abs() < 1e-6);
    assert!(app.prefs_dirty);

    app.prefs_dirty = false;
    send_ctrl_key(&ctx, &mut app, Key::Minus);
    assert!((ctx.zoom_factor() - 1.35).abs() < 1e-5);
    assert!((app.settings.ui_zoom - 0.9).abs() < 1e-6);
    assert!(app.prefs_dirty);

    app.prefs_dirty = false;
    send_ctrl_key(&ctx, &mut app, Key::Num0);
    assert!((ctx.zoom_factor() - 1.5).abs() < 1e-5);
    assert!((app.settings.ui_zoom - DEFAULT_UI_ZOOM).abs() < 1e-6);
    assert!(app.prefs_dirty);

    // Resetting again when already at default does not re-dirty settings.
    app.prefs_dirty = false;
    send_ctrl_key(&ctx, &mut app, Key::Num0);
    assert!(!app.prefs_dirty);

    // AltGr+0 (Ctrl+Alt+0, e.g. typing `}` on European keyboards) must not reset zoom.
    app.settings.ui_zoom = 1.2;
    ctx.set_zoom_factor(effective_zoom(1.5, 1.2));
    let _ = ctx.run(egui::RawInput::default(), |_| {});
    app.prefs_dirty = false;
    let altgr_zero = egui::RawInput {
        events: vec![
            egui::Event::Key {
                key: Key::Num0,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::COMMAND.plus(Modifiers::ALT),
            },
            egui::Event::Text("}".into()),
        ],
        ..Default::default()
    };
    let _ = ctx.run(altgr_zero, |ctx| {
        app.handle_zoom_shortcuts(ctx);
    });
    let _ = ctx.run(egui::RawInput::default(), |_| {});
    assert!((app.settings.ui_zoom - 1.2).abs() < 1e-6);
    assert!(!app.prefs_dirty);
}

#[test]
fn capture_window_size_skips_stale_inner_rect_on_zoom_transition_frame() {
    let ctx = egui::Context::default();
    let mut loaded = test_loaded_settings();
    loaded.settings.window_size = [1200.0, 800.0];
    let mut app = ContraApp::new(&ctx, LaunchTarget::Empty, loaded, 1.0);

    // Queue a zoom change from 1.0 -> 2.0 (takes effect in begin_pass of the next frame).
    ctx.set_zoom_factor(2.0);

    // Simulate the transition frame where egui-winit computed `vp.inner_rect` at the old
    // zoom (1.0 -> 1200x800 points) before `begin_pass` switched `zoom_factor` to 2.0.
    let mut stale_input = egui::RawInput::default();
    stale_input
        .viewports
        .entry(egui::ViewportId::ROOT)
        .or_default()
        .inner_rect = Some(egui::Rect::from_min_size(
        egui::pos2(0.0, 0.0),
        egui::vec2(1200.0, 800.0),
    ));
    let _ = ctx.run(stale_input, |ctx| {
        app.capture_window_size(ctx);
    });
    assert_eq!(app.settings.window_size, [1200.0, 800.0]);
    assert!(!app.window_size_dirty);

    // On the following steady-state frame (`inner_rect` computed at zoom 2.0 -> 700x450 pts
    // for a 1400x900 logical window), resizing is captured accurately.
    let mut steady_input = egui::RawInput::default();
    steady_input
        .viewports
        .entry(egui::ViewportId::ROOT)
        .or_default()
        .inner_rect = Some(egui::Rect::from_min_size(
        egui::pos2(0.0, 0.0),
        egui::vec2(700.0, 450.0),
    ));
    let _ = ctx.run(steady_input, |ctx| {
        app.capture_window_size(ctx);
    });
    assert_eq!(app.settings.window_size, [1400.0, 900.0]);
    assert!(app.window_size_dirty);
}

#[test]
fn tab_navigation_move_and_fullscreen_shortcuts_work() {
    let ctx = egui::Context::default();
    let mut app = ContraApp::new(&ctx, LaunchTarget::Empty, test_loaded_settings(), 1.0);
    app.push_launcher_tab();
    app.push_launcher_tab();
    let ids: Vec<u64> = app.tabs.iter().map(|t| t.id).collect();
    assert_eq!(app.active, 2);

    let send = |ctx: &egui::Context, app: &mut ContraApp, modifiers: Modifiers, key: Key| {
        let input = egui::RawInput {
            events: vec![egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers,
            }],
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| {
            app.handle_window_shortcuts(ctx);
        });
    };

    // Ctrl+Alt+PageUp / PageDown step across tabs.
    let cmd_alt = Modifiers::COMMAND.plus(Modifiers::ALT);
    send(&ctx, &mut app, cmd_alt, Key::PageUp);
    assert_eq!(app.active, 1);
    send(&ctx, &mut app, cmd_alt, Key::PageDown);
    assert_eq!(app.active, 2);

    // Shift+Ctrl+Alt+PageUp / PageDown reorder the active tab.
    let cmd_alt_shift = cmd_alt.plus(Modifiers::SHIFT);
    send(&ctx, &mut app, cmd_alt_shift, Key::PageUp);
    assert_eq!(app.active, 1);
    assert_eq!(app.tabs.iter().map(|t| t.id).collect::<Vec<_>>(), vec![ids[0], ids[2], ids[1]]);
    send(&ctx, &mut app, cmd_alt_shift, Key::PageDown);
    assert_eq!(app.active, 2);
    assert_eq!(app.tabs.iter().map(|t| t.id).collect::<Vec<_>>(), ids);

    // F11 toggles fullscreen state.
    assert!(!app.is_fullscreen);
    send(&ctx, &mut app, Modifiers::NONE, Key::F11);
    assert!(app.is_fullscreen);
    send(&ctx, &mut app, Modifiers::NONE, Key::F11);
    assert!(!app.is_fullscreen);

    // Alt+X toggles maximized state, and exits fullscreen into maximized when fullscreen.
    assert!(!app.is_maximized);
    send(&ctx, &mut app, Modifiers::ALT, Key::X);
    assert!(app.is_maximized);
    send(&ctx, &mut app, Modifiers::ALT, Key::X);
    assert!(!app.is_maximized);
    send(&ctx, &mut app, Modifiers::NONE, Key::F11);
    assert!(app.is_fullscreen);
    send(&ctx, &mut app, Modifiers::ALT, Key::X);
    assert!(!app.is_fullscreen);
    assert!(app.is_maximized);

    // Ctrl+? (Shift+Ctrl+/) opens Settings directly on the Shortcuts tab; plain Ctrl+/ does not.
    let cmd_shift = Modifiers::COMMAND.plus(Modifiers::SHIFT);
    assert!(!app.settings_dialog.open);
    send(&ctx, &mut app, Modifiers::COMMAND, Key::Slash);
    assert!(!app.settings_dialog.open);

    for (mods, key) in [
        (cmd_shift, Key::Slash),
        (cmd_shift, Key::Questionmark),
        (Modifiers::COMMAND, Key::Questionmark),
    ] {
        app.settings_dialog = SettingsDialog::default();
        send(&ctx, &mut app, mods, key);
        assert!(app.settings_dialog.open);
        assert!(app.settings_dialog.is_shortcuts_tab_active());
    }

    // Pressing Shift+Ctrl+/ while Settings is open on another tab switches to Shortcuts,
    // while tab-management shortcuts (Ctrl+N, Ctrl+W, Alt+1..0) are blocked behind Settings.
    app.settings_dialog = SettingsDialog::default();
    app.settings_dialog.open();
    let tab_count_before = app.tabs.len();
    send(&ctx, &mut app, Modifiers::COMMAND, Key::N);
    assert_eq!(app.tabs.len(), tab_count_before);
    send(&ctx, &mut app, Modifiers::COMMAND, Key::W);
    assert_eq!(app.tabs.len(), tab_count_before);
    assert!(!app.settings_dialog.is_shortcuts_tab_active());
    send(&ctx, &mut app, cmd_shift, Key::Slash);
    assert!(app.settings_dialog.open);
    assert!(app.settings_dialog.is_shortcuts_tab_active());
    app.settings_dialog.open = false;

    // Escape dismisses the unsaved-changes confirmation dialog.
    app.pending_quit = true;
    assert!(app.has_modal_open());
    let esc_input = egui::RawInput {
        events: vec![egui::Event::Key {
            key: Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        }],
        ..Default::default()
    };
    let _ = ctx.run(esc_input, |ctx| {
        app.show_unsaved_dialog(ctx);
    });
    assert!(!app.pending_quit);
    assert!(!app.has_modal_open());
}

#[test]
fn git_entry_specs_pairs_renamed_paths_and_sets_right_worktree_match() {
    let entry = GitEntry {
        repo_root: PathBuf::from("/repo"),
        tree_path: PathBuf::from("src/new.rs"),
        rel_path: PathBuf::from("src/new.rs"),
        orig_path: Some(PathBuf::from("src/old.rs")),
        status_code: "R95".into(),
        similarity: Some(95),
        kind: GitStatusKind::Renamed,
        left_present: true,
        right_present: true,
        right_is_symlink: false,
    };
    let left = GitSide::Tree {
        rev: "abc1234".into(),
        label: "abc1234".into(),
    };
    let right = GitSide::Tree {
        rev: "def5678".into(),
        label: "def5678".into(),
    };
    let specs = git_entry_specs(&left, &right, &entry);
    assert_eq!(specs.len(), 2);
    assert_eq!(specs[0].label, "abc1234:src/old.rs");
    assert!(specs[0].save_path.is_none());
    assert_eq!(specs[1].label, "def5678:src/new.rs");
    assert!(specs[1].save_path.is_none());
    assert!(matches!(
        specs[0].source,
        PaneSource::GitBlob {
            worktree_match: None,
            ..
        }
    ));
    assert!(matches!(
        &specs[1].source,
        PaneSource::GitBlob {
            worktree_match: Some(p),
            ..
        } if p == std::path::Path::new("/repo/src/new.rs")
    ));

    // Added files on the right also allow worktree matching (both Tree and Index).
    let added = GitEntry {
        repo_root: PathBuf::from("/repo"),
        tree_path: PathBuf::from("src/added.rs"),
        rel_path: PathBuf::from("src/added.rs"),
        orig_path: None,
        status_code: "A".into(),
        similarity: None,
        kind: GitStatusKind::Added,
        left_present: false,
        right_present: true,
        right_is_symlink: false,
    };
    let added_specs = git_entry_specs(&left, &GitSide::Index, &added);
    assert!(matches!(
        added_specs[0].source,
        PaneSource::Empty { read_only: true, .. }
    ));
    assert!(matches!(
        &added_specs[1].source,
        PaneSource::GitBlob {
            worktree_match: Some(p),
            ..
        } if p == std::path::Path::new("/repo/src/added.rs")
    ));

    // Deleted files and right-side symlinks never set worktree_match.
    let deleted = GitEntry {
        repo_root: PathBuf::from("/repo"),
        tree_path: PathBuf::from("src/gone.rs"),
        rel_path: PathBuf::from("src/gone.rs"),
        orig_path: None,
        status_code: "D".into(),
        similarity: None,
        kind: GitStatusKind::Deleted,
        left_present: true,
        right_present: false,
        right_is_symlink: false,
    };
    let deleted_specs = git_entry_specs(&left, &right, &deleted);
    assert!(matches!(
        deleted_specs[1].source,
        PaneSource::Empty { read_only: true, .. }
    ));
    assert!(matches!(
        deleted_specs[1].reload_source,
        Some(PaneSource::GitBlob {
            worktree_match: None,
            ..
        })
    ));

    let symlink_entry = GitEntry {
        repo_root: PathBuf::from("/repo"),
        tree_path: PathBuf::from("link.txt"),
        rel_path: PathBuf::from("link.txt"),
        orig_path: None,
        status_code: "T".into(),
        similarity: None,
        kind: GitStatusKind::Modified,
        left_present: true,
        right_present: true,
        right_is_symlink: true,
    };
    let sym_specs = git_entry_specs(&left, &right, &symlink_entry);
    assert!(matches!(
        sym_specs[1].source,
        PaneSource::GitBlob {
            worktree_match: None,
            ..
        }
    ));
}

#[test]
fn alt_x_maximize_does_not_insert_x_into_focused_editable_pane() {
    let dir = tempfile::tempdir().unwrap();
    // Use paths that do not exist yet so both panes open synchronously as editable
    // empty buffers without waiting on the background file loader thread.
    let left_path = dir.path().join("left.txt");
    let right_path = dir.path().join("right.txt");

    let ctx = egui::Context::default();
    let mut app = ContraApp::new(
        &ctx,
        LaunchTarget::Files {
            paths: vec![left_path, right_path],
            labels: Vec::new(),
            output: None,
        },
        test_loaded_settings(),
        1.0,
    );
    let run_frame = |ctx: &egui::Context, app: &mut ContraApp, events: Vec<egui::Event>| {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1000.0, 600.0),
            )),
            events,
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| {
            app.handle_window_shortcuts(ctx);
            egui::CentralPanel::default().show(ctx, |ui| {
                let palette = Palette::for_theme(app.settings.theme)
                    .with_diff_color_strength(app.settings.diff_color_strength);
                let ext_editor = app.settings.external_editor_config();
                let view_opts = crate::editor_pane::EditorViewOptions::default();
                let mut appearance = crate::diff_view::DiffAppearance {
                    theme: &mut app.settings.theme,
                    diff_color_strength: &mut app.settings.diff_color_strength,
                    font_family: &mut app.settings.font_family,
                    font_size: &mut app.settings.font_size,
                    syntax_highlight: &mut app.settings.syntax_highlight,
                    wrap_lines: &mut app.settings.wrap_lines,
                    wrap_to_window: &mut app.settings.wrap_to_window,
                    wrap_width: &mut app.settings.wrap_width,
                    pane_splits: &mut app.settings.diff_pane_splits,
                    font_catalog: &app.font_catalog,
                    markdown_cache: &mut app.markdown_cache,
                };
                if let Tab::FileDiff(tab) = &mut app.tabs[0].kind {
                    tab.show(
                        ui,
                        &mut app.settings.file_diff,
                        &mut appearance,
                        &palette,
                        app.font_generation,
                        view_opts,
                        &ext_editor,
                        true,
                    );
                }
            });
        });
    };

    // Run initial frames so the editable right pane finishes loading and acquires focus.
    run_frame(&ctx, &mut app, Vec::new());
    run_frame(&ctx, &mut app, Vec::new());

    // Simulate `egui-winit` emitting both `Event::Key(X, ALT)` and `Event::Text("x")`.
    run_frame(
        &ctx,
        &mut app,
        vec![
            egui::Event::Key {
                key: Key::X,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::ALT,
            },
            egui::Event::Text("x".into()),
        ],
    );

    assert!(app.is_maximized);
    assert!(!app.tabs[0].kind.has_unsaved());

    // Confirm the pane actually had focus and accepts ordinary text on the next frame.
    run_frame(&ctx, &mut app, vec![egui::Event::Text("q".into())]);
    assert!(app.tabs[0].kind.has_unsaved());
}

#[test]
fn window_title_formats_git_repo_and_nearest_common_parent_dirs() {
    let cwd = Path::new("/home/omakoto/src/meldrs");
    let home = Path::new("/home/omakoto");

    assert_eq!(
        LaunchTarget::Empty.window_title_with_env(Some(cwd), Some(home)),
        "contra"
    );
    assert_eq!(
        LaunchTarget::GitLog {
            repo_root: PathBuf::from("/home/omakoto/src/meldrs"),
            subdir: None,
        }
        .window_title_with_env(Some(cwd), Some(home)),
        "contra [~/src/meldrs]"
    );
    assert_eq!(
        LaunchTarget::GitLog {
            repo_root: PathBuf::from("/home/omakoto/src/meldrs"),
            subdir: Some(PathBuf::from("src")),
        }
        .window_title_with_env(Some(cwd), Some(home)),
        "contra [~/src/meldrs]"
    );
    assert_eq!(
        LaunchTarget::GitDiff(GitDiffRequest::status(PathBuf::from("/android/main/f/b")))
            .window_title_with_env(Some(cwd), Some(home)),
        "contra [/android/main/f/b]"
    );
    assert_eq!(
        LaunchTarget::GitFile {
            repo_root: PathBuf::from("/home/omakoto"),
            rel_path: PathBuf::from("notes.txt"),
            abs_path: PathBuf::from("/home/omakoto/notes.txt"),
            left_label: None,
            right_label: None,
        }
        .window_title_with_env(Some(cwd), Some(home)),
        "contra [~]"
    );

    // Sibling directories inside and outside HOME (avoiding false prefix match on home name).
    assert_eq!(
        LaunchTarget::Dirs {
            left: PathBuf::from("."),
            right: PathBuf::from("../other"),
        }
        .window_title_with_env(Some(cwd), Some(home)),
        "contra [~/src]"
    );
    assert_eq!(
        LaunchTarget::Dirs {
            left: PathBuf::from("/home/omakoto2/a"),
            right: PathBuf::from("/home/omakoto2/b"),
        }
        .window_title_with_env(Some(cwd), Some(home)),
        "contra [/home/omakoto2]"
    );

    // Files in same dir, nested subdirs, 3-way, and sharing only root `/`.
    assert_eq!(
        LaunchTarget::Files {
            paths: vec![PathBuf::from("a.txt"), PathBuf::from("b.txt")],
            labels: Vec::new(),
            output: None,
        }
        .window_title_with_env(Some(cwd), Some(home)),
        "contra [~/src/meldrs]"
    );
    assert_eq!(
        LaunchTarget::Files {
            paths: vec![
                PathBuf::from("/home/omakoto/proj/src/a.rs"),
                PathBuf::from("/home/omakoto/proj/tests/b.rs"),
                PathBuf::from("/home/omakoto/proj/benches/c.rs"),
            ],
            labels: Vec::new(),
            output: None,
        }
        .window_title_with_env(Some(cwd), Some(home)),
        "contra [~/proj]"
    );
    assert_eq!(
        LaunchTarget::Files {
            paths: vec![PathBuf::from("/tmp/a.txt"), PathBuf::from("/var/b.txt")],
            labels: Vec::new(),
            output: None,
        }
        .window_title_with_env(Some(cwd), Some(home)),
        "contra [/]"
    );

    // Edge cases: HOME=/ does not abbreviate paths, trailing slash on HOME, home=None,
    // `..` clamped above `/`, and relative `.` vs `sub` when cwd is unavailable.
    assert_eq!(
        format_window_title(Some(Path::new("/etc/foo")), Some(Path::new("/"))),
        "contra [/etc/foo]"
    );
    assert_eq!(
        format_window_title(
            Some(Path::new("/home/omakoto/src")),
            Some(Path::new("/home/omakoto/"))
        ),
        "contra [~/src]"
    );
    assert_eq!(
        format_window_title(Some(Path::new("/home/omakoto/src")), None),
        "contra [/home/omakoto/src]"
    );
    assert_eq!(
        normalize_path(Path::new("/../../tmp/a"), None),
        PathBuf::from("/tmp/a")
    );
    assert_eq!(
        LaunchTarget::Files {
            paths: vec![PathBuf::from("a.txt"), PathBuf::from("sub/b.txt")],
            labels: Vec::new(),
            output: None,
        }
        .window_title_with_env(None, Some(home)),
        "contra [.]"
    );
    assert_eq!(
        LaunchTarget::Dirs {
            left: PathBuf::from("."),
            right: PathBuf::from("sub"),
        }
        .window_title_with_env(None, Some(home)),
        "contra [.]"
    );
}

#[test]
fn sync_window_title_updates_viewport_only_when_active_tab_title_changes() {
    let ctx = egui::Context::default();
    let dir = tempfile::tempdir().unwrap();
    let left_path = dir.path().join("a.txt");
    let right_path = dir.path().join("b.txt");
    let mut app = ContraApp::new(
        &ctx,
        LaunchTarget::Files {
            paths: vec![left_path, right_path],
            labels: Vec::new(),
            output: None,
        },
        test_loaded_settings(),
        1.0,
    );
    let expected_files_title = window_title_for_dir(dir.path());
    assert_eq!(app.active_window_title(), expected_files_title);

    let collect_title_cmds = |ctx: &egui::Context, app: &mut ContraApp| -> Vec<String> {
        let output = ctx.run(egui::RawInput::default(), |ctx| {
            app.sync_window_title(ctx);
        });
        output
            .viewport_output
            .get(&egui::ViewportId::ROOT)
            .map(|v| {
                v.commands
                    .iter()
                    .filter_map(|cmd| match cmd {
                        egui::ViewportCommand::Title(t) => Some(t.clone()),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default()
    };

    // Initial title matches startup ViewportBuilder title, so no redundant command is emitted.
    assert!(collect_title_cmds(&ctx, &mut app).is_empty());

    // Switching to a new launcher tab emits `"contra"`.
    app.push_launcher_tab();
    assert_eq!(collect_title_cmds(&ctx, &mut app), vec!["contra".to_owned()]);
    // Staying on the same tab emits nothing.
    assert!(collect_title_cmds(&ctx, &mut app).is_empty());

    // Opening a two-sided and single-sided dir action computes the right parent dir title.
    let sub_a = dir.path().join("dir_a/sub");
    let sub_b = dir.path().join("dir_b/sub");
    app.open_dir_action(
        &ctx,
        DirOpenAction {
            rel_path: PathBuf::from("sub/f.txt"),
            left: Some(sub_a.join("f.txt")),
            right: Some(sub_b.join("f.txt")),
            left_root: None,
            right_root: None,
        },
    );
    assert_eq!(
        collect_title_cmds(&ctx, &mut app),
        vec![expected_files_title.clone()]
    );
    app.open_dir_action(
        &ctx,
        DirOpenAction {
            rel_path: PathBuf::from("sub/only.txt"),
            left: Some(sub_a.join("only.txt")),
            right: None,
            left_root: None,
            right_root: None,
        },
    );
    assert_eq!(
        collect_title_cmds(&ctx, &mut app),
        vec![window_title_for_dir(&sub_a)]
    );

    // Opening a git action uses the entry's repo_root (e.g. submodule root).
    let submod_root = dir.path().join("submod");
    app.open_git_action(
        &ctx,
        GitOpenAction {
            left: GitSide::Tree {
                rev: "HEAD".into(),
                label: "HEAD".into(),
            },
            right: GitSide::Worktree,
            entry: GitEntry {
                repo_root: submod_root.clone(),
                tree_path: PathBuf::from("submod/file.rs"),
                rel_path: PathBuf::from("file.rs"),
                orig_path: None,
                status_code: "M".into(),
                similarity: None,
                kind: GitStatusKind::Modified,
                left_present: true,
                right_present: true,
                right_is_symlink: false,
            },
        },
    );
    assert_eq!(
        collect_title_cmds(&ctx, &mut app),
        vec![window_title_for_dir(&submod_root)]
    );

    // Closing non-last tabs restores the remaining tab's title; closing the last
    // tab requests window close without resetting the title to `"contra"`.
    while app.tabs.len() > 1 {
        app.force_close_tab(&ctx, app.tabs.len() - 1);
    }
    assert_eq!(
        collect_title_cmds(&ctx, &mut app),
        vec![expected_files_title]
    );
    let close_output = ctx.run(egui::RawInput::default(), |ctx| {
        app.force_close_tab(ctx, 0);
        app.sync_window_title(ctx);
    });
    assert!(app.allow_close);
    assert!(root_viewport_cmds(&close_output)
        .contains(&egui::ViewportCommand::Close));
    assert!(!root_viewport_cmds(&close_output)
        .iter()
        .any(|cmd| matches!(cmd, egui::ViewportCommand::Title(_))));
}

/// Marks loaded settings read-only so `ContraApp` tests never attempt to write
/// the user's real `settings.json`.
fn test_loaded_settings() -> LoadedSettings {
    LoadedSettings {
        settings: Settings::default(),
        load_failed: true,
    }
}

fn key_press_event(key: Key, modifiers: Modifiers) -> egui::Event {
    egui::Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers,
    }
}

fn primary_click_events(pos: egui::Pos2) -> Vec<egui::Event> {
    vec![
        egui::Event::PointerMoved(pos),
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: Modifiers::NONE,
        },
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: Modifiers::NONE,
        },
    ]
}

fn run_app_frame(
    ctx: &egui::Context,
    app: &mut ContraApp,
    events: Vec<egui::Event>,
    close_requested: bool,
) -> egui::FullOutput {
    let mut input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1000.0, 600.0),
        )),
        events,
        ..Default::default()
    };
    if close_requested {
        input
            .viewports
            .entry(egui::ViewportId::ROOT)
            .or_default()
            .events
            .push(egui::ViewportEvent::Close);
    }
    ctx.run(input, |ctx| {
        app.update_ui(ctx);
    })
}

fn root_viewport_cmds(output: &egui::FullOutput) -> &[egui::ViewportCommand] {
    output
        .viewport_output
        .get(&egui::ViewportId::ROOT)
        .map(|v| v.commands.as_slice())
        .unwrap_or(&[])
}

fn find_all_label_centers(shapes: &[egui::epaint::ClippedShape], label: &str) -> Vec<egui::Pos2> {
    fn visit(shape: &egui::epaint::Shape, label: &str, out: &mut Vec<egui::Pos2>) {
        match shape {
            egui::epaint::Shape::Text(ts) if ts.galley.text() == label => {
                out.push(ts.galley.rect.translate(ts.pos.to_vec2()).center());
            }
            egui::epaint::Shape::Vec(list) => {
                for s in list {
                    visit(s, label, out);
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    for cs in shapes {
        visit(&cs.shape, label, &mut out);
    }
    out
}

fn find_label_center(shapes: &[egui::epaint::ClippedShape], label: &str) -> Option<egui::Pos2> {
    find_all_label_centers(shapes, label).into_iter().next()
}

#[test]
fn closing_last_clean_tab_closes_app_via_shortcut_and_tab_bar_button() {
    // Closing a single Launcher tab with Ctrl+W closes the app cleanly.
    let ctx = egui::Context::default();
    let mut launcher_app =
        ContraApp::new(&ctx, LaunchTarget::Empty, test_loaded_settings(), 1.0);
    let out = run_app_frame(
        &ctx,
        &mut launcher_app,
        vec![key_press_event(Key::W, Modifiers::COMMAND)],
        false,
    );
    assert!(launcher_app.allow_close);
    assert!(root_viewport_cmds(&out).contains(&egui::ViewportCommand::Close));
    let confirm_out = run_app_frame(&ctx, &mut launcher_app, Vec::new(), true);
    assert!(!root_viewport_cmds(&confirm_out).contains(&egui::ViewportCommand::CancelClose));

    // With two tabs open, closing the first tab keeps the app open; clicking the
    // remaining tab's close button closes the app.
    let dir = tempfile::tempdir().unwrap();
    let ctx2 = egui::Context::default();
    let mut app = ContraApp::new(
        &ctx2,
        LaunchTarget::Files {
            paths: vec![dir.path().join("a.txt"), dir.path().join("b.txt")],
            labels: Vec::new(),
            output: None,
        },
        test_loaded_settings(),
        1.0,
    );
    app.push_launcher_tab();
    assert_eq!(app.tabs.len(), 2);

    let first_close = run_app_frame(
        &ctx2,
        &mut app,
        vec![key_press_event(Key::W, Modifiers::COMMAND)],
        false,
    );
    assert_eq!(app.tabs.len(), 1);
    assert!(!app.allow_close);
    assert!(!root_viewport_cmds(&first_close).contains(&egui::ViewportCommand::Close));

    let close_btn = find_label_center(&first_close.shapes, "×")
        .expect("tab bar close button should be rendered");
    let last_close = run_app_frame(&ctx2, &mut app, primary_click_events(close_btn), false);
    assert!(app.allow_close);
    assert!(root_viewport_cmds(&last_close).contains(&egui::ViewportCommand::Close));
    let confirm_out = run_app_frame(&ctx2, &mut app, Vec::new(), true);
    assert!(!root_viewport_cmds(&confirm_out).contains(&egui::ViewportCommand::CancelClose));
}

#[test]
fn closing_last_dirty_tab_prompts_and_handles_cancel_failed_save_and_discard() {
    let dir = tempfile::tempdir().unwrap();
    let left_path = dir.path().join("left.txt");
    let right_path = dir.path().join("right.txt");
    std::fs::write(&left_path, "left\n").unwrap();
    std::fs::write(&right_path, "right\n").unwrap();

    let ctx = egui::Context::default();
    let mut app = ContraApp::new(
        &ctx,
        LaunchTarget::Files {
            paths: vec![left_path, right_path.clone()],
            labels: Vec::new(),
            output: None,
        },
        test_loaded_settings(),
        1.0,
    );
    let mut loaded = false;
    for _ in 0..200 {
        let _ = run_app_frame(&ctx, &mut app, Vec::new(), false);
        if matches!(&app.tabs[0].kind, Tab::FileDiff(tab) if !tab.is_loading()) {
            loaded = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(loaded, "file diff tab should finish loading");
    // Run one extra frame so the loaded editable right pane acquires focus.
    let _ = run_app_frame(&ctx, &mut app, Vec::new(), false);
    let _ = run_app_frame(&ctx, &mut app, vec![egui::Event::Text("X".into())], false);
    assert!(app.tabs[0].kind.has_unsaved());

    // Ctrl+W on the last dirty tab opens confirmation instead of closing.
    let prompt_out = run_app_frame(
        &ctx,
        &mut app,
        vec![key_press_event(Key::W, Modifiers::COMMAND)],
        false,
    );
    assert!(app.pending_close_id.is_some());
    assert!(!app.allow_close);
    assert!(!root_viewport_cmds(&prompt_out).contains(&egui::ViewportCommand::Close));

    // Escape cancels closing and keeps the tab and app open.
    let cancel_out = run_app_frame(
        &ctx,
        &mut app,
        vec![key_press_event(Key::Escape, Modifiers::NONE)],
        false,
    );
    assert!(app.pending_close_id.is_none());
    assert!(!app.allow_close);
    assert!(!root_viewport_cmds(&cancel_out).contains(&egui::ViewportCommand::Close));

    // External disk modification makes "Save & Close" fail and open a conflict modal
    // without closing the app (even if an OS close request also set pending_quit).
    std::fs::write(&right_path, "modified externally on disk!\n").unwrap();
    let _ = run_app_frame(
        &ctx,
        &mut app,
        vec![key_press_event(Key::W, Modifiers::COMMAND)],
        false,
    );
    // Send an overlapping OS close request while the tab-close modal is open.
    let prompt_out = run_app_frame(&ctx, &mut app, Vec::new(), true);
    assert!(app.pending_close_id.is_some());
    assert!(app.pending_quit);
    let save_pos = find_label_center(&prompt_out.shapes, "Save & Close")
        .expect("Save & Close button should be visible");
    let failed_save_out =
        run_app_frame(&ctx, &mut app, primary_click_events(save_pos), false);
    assert!(app.pending_close_id.is_none());
    assert!(!app.pending_quit);
    assert!(!app.allow_close);
    assert!(app.has_modal_open());
    assert!(!root_viewport_cmds(&failed_save_out).contains(&egui::ViewportCommand::Close));

    // Dismiss the conflict modal, trigger tab close again, then send an OS close request
    // while the tab-close prompt is open and confirm Discard closes the app cleanly
    // without triggering a second quit prompt.
    let _ = run_app_frame(
        &ctx,
        &mut app,
        vec![key_press_event(Key::Escape, Modifiers::NONE)],
        false,
    );
    assert!(!app.has_modal_open());
    let _ = run_app_frame(
        &ctx,
        &mut app,
        vec![key_press_event(Key::W, Modifiers::COMMAND)],
        false,
    );
    let prompt_out = run_app_frame(&ctx, &mut app, Vec::new(), true);
    assert!(app.pending_close_id.is_some());
    assert!(app.pending_quit);
    let discard_pos = find_label_center(&prompt_out.shapes, "Discard")
        .expect("Discard button should be visible");
    let discard_out = run_app_frame(&ctx, &mut app, primary_click_events(discard_pos), false);
    assert!(app.allow_close);
    assert!(app.pending_close_id.is_none());
    assert!(!app.pending_quit);
    assert!(root_viewport_cmds(&discard_out).contains(&egui::ViewportCommand::Close));

    let shutdown_out = run_app_frame(&ctx, &mut app, Vec::new(), true);
    assert!(!root_viewport_cmds(&shutdown_out).contains(&egui::ViewportCommand::CancelClose));
    assert!(!app.pending_quit);
}

#[test]
fn closing_last_dirty_tab_with_save_and_close_saves_then_closes_app() {
    let dir = tempfile::tempdir().unwrap();
    let left_path = dir.path().join("left.txt");
    let right_path = dir.path().join("right.txt");

    let ctx = egui::Context::default();
    let mut app = ContraApp::new(
        &ctx,
        LaunchTarget::Files {
            paths: vec![left_path, right_path.clone()],
            labels: Vec::new(),
            output: None,
        },
        test_loaded_settings(),
        1.0,
    );
    // Non-existent files open synchronously; run two frames so the right pane gets focus.
    let _ = run_app_frame(&ctx, &mut app, Vec::new(), false);
    let _ = run_app_frame(&ctx, &mut app, Vec::new(), false);
    let _ = run_app_frame(&ctx, &mut app, vec![egui::Event::Text("saved!".into())], false);
    assert!(app.tabs[0].kind.has_unsaved());

    let _ = run_app_frame(
        &ctx,
        &mut app,
        vec![key_press_event(Key::W, Modifiers::COMMAND)],
        false,
    );
    // Run one follow-up frame so the newly opened egui::Window finishes its initial sizing pass.
    let prompt_out = run_app_frame(&ctx, &mut app, Vec::new(), false);
    let save_pos = find_label_center(&prompt_out.shapes, "Save & Close")
        .expect("Save & Close button should be visible");
    let save_out = run_app_frame(&ctx, &mut app, primary_click_events(save_pos), false);
    assert!(app.allow_close);
    assert!(app.pending_close_id.is_none());
    assert!(root_viewport_cmds(&save_out).contains(&egui::ViewportCommand::Close));
    assert_eq!(std::fs::read_to_string(&right_path).unwrap(), "saved!");

    let shutdown_out = run_app_frame(&ctx, &mut app, Vec::new(), true);
    assert!(!root_viewport_cmds(&shutdown_out).contains(&egui::ViewportCommand::CancelClose));
}

#[test]
fn discarding_only_dirty_tab_with_pending_quit_completes_shutdown_across_multiple_tabs() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = egui::Context::default();
    let mut app = ContraApp::new(
        &ctx,
        LaunchTarget::Files {
            paths: vec![dir.path().join("left.txt"), dir.path().join("right.txt")],
            labels: Vec::new(),
            output: None,
        },
        test_loaded_settings(),
        1.0,
    );
    let _ = run_app_frame(&ctx, &mut app, Vec::new(), false);
    let _ = run_app_frame(&ctx, &mut app, Vec::new(), false);
    let _ = run_app_frame(&ctx, &mut app, vec![egui::Event::Text("edit".into())], false);
    assert!(app.tabs[0].kind.has_unsaved());

    // Add a second clean tab while keeping the dirty tab active.
    app.push_launcher_tab();
    app.active = 0;
    assert_eq!(app.tabs.len(), 2);

    // Open tab-close modal for the dirty tab, then trigger an OS close request.
    let _ = run_app_frame(
        &ctx,
        &mut app,
        vec![key_press_event(Key::W, Modifiers::COMMAND)],
        false,
    );
    let prompt_out = run_app_frame(&ctx, &mut app, Vec::new(), true);
    assert!(app.pending_close_id.is_some());
    assert!(app.pending_quit);

    // Discarding the only dirty tab leaves only clean tabs, so the pending quit completes
    // immediately without prompting again.
    let discard_pos = find_label_center(&prompt_out.shapes, "Discard")
        .expect("Discard button should be visible");
    let discard_out = run_app_frame(&ctx, &mut app, primary_click_events(discard_pos), false);
    assert!(app.allow_close);
    assert!(app.pending_close_id.is_none());
    assert!(!app.pending_quit);
    assert!(root_viewport_cmds(&discard_out).contains(&egui::ViewportCommand::Close));

    let shutdown_out = run_app_frame(&ctx, &mut app, Vec::new(), true);
    assert!(!root_viewport_cmds(&shutdown_out).contains(&egui::ViewportCommand::CancelClose));
}

#[test]
fn launcher_tab_paints_embedded_app_icon() {
    let ctx = egui::Context::default();
    let mut app = ContraApp::new(&ctx, LaunchTarget::Empty, test_loaded_settings(), 1.0);
    let out = run_app_frame(&ctx, &mut app, Vec::new(), false);
    let app_icon_id = crate::icon::ui_texture(&ctx)
        .expect("app icon texture should be cached")
        .id();
    let icon_rect = crate::icon::find_texture_bounds(&out.shapes, app_icon_id)
        .expect("Launcher tab should paint the embedded app icon");
    assert!((icon_rect.width() - 56.0).abs() <= 1.0);
    assert!((icon_rect.height() - 56.0).abs() <= 1.0);
    assert!(icon_rect.left() >= 0.0 && icon_rect.right() <= 1000.0);
    let heading_center = find_label_center(&out.shapes, "contra — New Comparison")
        .expect("Launcher heading should be visible");
    assert!(
        icon_rect.bottom() <= heading_center.y,
        "Launcher icon should appear above the heading: icon={icon_rect:?}, heading={heading_center:?}"
    );

    // Verify Launcher stays functional in ThreeWayFile mode at MIN_WINDOW_SIZE with large UI fonts.
    crate::fonts::apply_ui_font_size(&ctx, 32.0);
    if let Tab::Launcher(state) = &mut app.tabs[0].kind {
        state.mode = LauncherMode::ThreeWayFile;
    }
    let min_rect = egui::Rect::from_min_size(
        egui::pos2(0.0, 0.0),
        egui::vec2(
            crate::settings::MIN_WINDOW_SIZE[0],
            crate::settings::MIN_WINDOW_SIZE[1],
        ),
    );
    let compact_out = ctx.run(
        egui::RawInput {
            screen_rect: Some(min_rect),
            ..Default::default()
        },
        |ctx| {
            app.update_ui(ctx);
        },
    );
    let compact_icon = crate::icon::find_texture_bounds(&compact_out.shapes, app_icon_id)
        .expect("Launcher icon should render at MIN_WINDOW_SIZE");
    assert!(compact_icon.left() >= 0.0 && compact_icon.right() <= min_rect.right() + 1.0);
}

#[test]
fn first_frame_defers_syntax_highlighting_and_requests_repaint_for_file_diff() {
    let dir = tempfile::tempdir().unwrap();
    let left = dir.path().join("a.rs");
    let right = dir.path().join("b.rs");
    std::fs::write(&left, "fn main() { let x = 1; }\n").unwrap();
    std::fs::write(&right, "fn main() { let x = 2; }\n").unwrap();

    let ctx = egui::Context::default();
    let repaints = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = Arc::clone(&repaints);
    ctx.set_request_repaint_callback(move |_| {
        counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    });

    let mut loaded = test_loaded_settings();
    loaded.settings.syntax_highlight = true;
    let mut app = ContraApp::new(
        &ctx,
        LaunchTarget::Files {
            paths: vec![left, right],
            labels: vec![],
            output: None,
        },
        loaded,
        1.0,
    );
    assert!(!app.has_presented_first_frame);

    let before = repaints.load(std::sync::atomic::Ordering::SeqCst);
    let run_frame = |app: &mut ContraApp| {
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::pos2(0.0, 0.0),
                    egui::vec2(1000.0, 600.0),
                )),
                ..Default::default()
            },
            |ctx| {
                app.update_ui(ctx);
            },
        );
    };
    // Give the background loader a moment to finish before Frame 0 so Frame 0
    // actually renders loaded panes with syntax highlighting suppressed.
    std::thread::sleep(std::time::Duration::from_millis(50));
    run_frame(&mut app);
    assert!(app.has_presented_first_frame);
    assert!(
        repaints.load(std::sync::atomic::Ordering::SeqCst) > before,
        "Frame 0 should request a repaint so Frame 1 applies syntax highlighting"
    );
    // The persisted user setting remains enabled while Frame 0 defers highlighting.
    assert!(app.settings.syntax_highlight);
    if let Tab::FileDiff(file_tab) = &app.tabs[0].kind {
        assert_eq!(
            file_tab.last_rendered_syntax_highlight(),
            Some(false),
            "Frame 0 must render without syntax highlighting"
        );
    } else {
        panic!("expected FileDiff tab");
    }

    // Frame 1 restores syntax highlighting automatically.
    run_frame(&mut app);
    if let Tab::FileDiff(file_tab) = &app.tabs[0].kind {
        assert_eq!(
            file_tab.last_rendered_syntax_highlight(),
            Some(true),
            "Frame 1 must re-enable syntax highlighting"
        );
    } else {
        panic!("expected FileDiff tab");
    }
}

#[test]
fn ctrl_question_opens_shortcuts_surrenders_focus_and_closes_on_escape() {
    let dir = tempfile::tempdir().unwrap();
    let left_path = dir.path().join("left.txt");
    let right_path = dir.path().join("right.txt");
    std::fs::write(&left_path, "left content\n").unwrap();
    std::fs::write(&right_path, "right content\n").unwrap();

    let ctx = egui::Context::default();
    let mut app = ContraApp::new(
        &ctx,
        LaunchTarget::Files {
            paths: vec![left_path, right_path],
            labels: vec![],
            output: None,
        },
        test_loaded_settings(),
        1.0,
    );
    let run_frame = |app: &mut ContraApp, events: Vec<egui::Event>| {
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::pos2(0.0, 0.0),
                    egui::vec2(1000.0, 600.0),
                )),
                events,
                ..Default::default()
            },
            |ctx| {
                app.update_ui(ctx);
            },
        );
    };
    let key_evt = |modifiers: Modifiers, key: Key| egui::Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers,
    };

    // Wait for background file load and let the default focused editor pane gain focus.
    for _ in 0..40 {
        run_frame(&mut app, vec![]);
        if !app.tabs[0].kind.has_unsaved() && ctx.memory(|m| m.focused()).is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(ctx.memory(|m| m.focused()).is_some(), "editor pane should be focused");

    // Shift+Ctrl+/ with companion '?' text opens Settings on Shortcuts, drops '?' and
    // surrenders editor focus so the background buffer is not mutated.
    let cmd_shift = Modifiers::COMMAND.plus(Modifiers::SHIFT);
    run_frame(
        &mut app,
        vec![key_evt(cmd_shift, Key::Slash), egui::Event::Text("?".into())],
    );
    assert!(app.settings_dialog.open);
    assert!(app.settings_dialog.is_shortcuts_tab_active());
    assert!(!app.tabs[0].kind.has_unsaved());
    assert!(ctx.memory(|m| m.focused()).is_none());

    // Subsequent typing while Shortcuts is open must not mutate the background editor pane.
    run_frame(&mut app, vec![egui::Event::Text("x".into())]);
    assert!(!app.tabs[0].kind.has_unsaved());

    // A single Escape closes Settings and restores focus to the active FileDiff pane.
    run_frame(&mut app, vec![key_evt(Modifiers::NONE, Key::Escape)]);
    assert!(!app.settings_dialog.open);
    run_frame(&mut app, vec![]);
    assert!(ctx.memory(|m| m.focused()).is_some());

    // Ctrl+? is ignored while a modal confirmation dialog is open.
    app.pending_quit = true;
    run_frame(&mut app, vec![key_evt(cmd_shift, Key::Slash)]);
    assert!(!app.settings_dialog.open);
}

#[test]
fn custom_titlebar_handles_window_controls_drag_and_resize_edges() {
    use egui::viewport::ResizeDirection;

    let rect = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(800.0, 600.0));
    assert_eq!(window_resize_direction(rect, egui::pos2(400.0, 300.0)), None);
    assert_eq!(window_resize_direction(rect, egui::pos2(-1.0, 300.0)), None);
    assert_eq!(
        window_resize_direction(rect, egui::pos2(2.0, 2.0)),
        Some(ResizeDirection::NorthWest)
    );
    assert_eq!(
        window_resize_direction(rect, egui::pos2(798.0, 2.0)),
        Some(ResizeDirection::NorthEast)
    );
    assert_eq!(
        window_resize_direction(rect, egui::pos2(2.0, 598.0)),
        Some(ResizeDirection::SouthWest)
    );
    assert_eq!(
        window_resize_direction(rect, egui::pos2(798.0, 598.0)),
        Some(ResizeDirection::SouthEast)
    );
    assert_eq!(
        window_resize_direction(rect, egui::pos2(400.0, 2.0)),
        Some(ResizeDirection::North)
    );
    assert_eq!(
        window_resize_direction(rect, egui::pos2(400.0, 598.0)),
        Some(ResizeDirection::South)
    );
    assert_eq!(
        window_resize_direction(rect, egui::pos2(2.0, 300.0)),
        Some(ResizeDirection::West)
    );
    assert_eq!(
        window_resize_direction(rect, egui::pos2(798.0, 300.0)),
        Some(ResizeDirection::East)
    );

    let ctx = egui::Context::default();
    let mut app = ContraApp::new(&ctx, LaunchTarget::Empty, test_loaded_settings(), 1.0)
        .with_custom_titlebar(true);
    let screen = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(800.0, 600.0));
    let sim_time = std::cell::Cell::new(1.0_f64);
    let run_events = |app: &mut ContraApp, events: Vec<egui::Event>| {
        let t = sim_time.get();
        sim_time.set(t + 0.02);
        ctx.run(
            egui::RawInput {
                time: Some(t),
                screen_rect: Some(screen),
                events,
                ..Default::default()
            },
            |ctx| app.update_ui(ctx),
        )
    };
    let click_at = |app: &mut ContraApp, pos: egui::Pos2| -> Vec<egui::ViewportCommand> {
        let _ = run_events(app, vec![egui::Event::PointerMoved(pos)]);
        let press_out = run_events(
            app,
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: Modifiers::NONE,
                },
            ],
        );
        let release_out = run_events(
            app,
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: Modifiers::NONE,
                },
            ],
        );
        let mut cmds = root_viewport_cmds(&press_out).to_vec();
        cmds.extend_from_slice(root_viewport_cmds(&release_out));
        cmds
    };

    // Initial layout frame.
    let _ = run_events(&mut app, vec![]);

    // Clicking Close in the 3..4pt overlap zone inside `controls_rect` sends Close,
    // NOT BeginResize (testing both press and release frames).
    let close_overlap_pos = egui::pos2(800.0 - 3.5, 3.5);
    let close_cmds = click_at(&mut app, close_overlap_pos);
    assert!(close_cmds.contains(&egui::ViewportCommand::Close));
    assert!(!close_cmds
        .iter()
        .any(|c| matches!(c, egui::ViewportCommand::BeginResize(_))));

    // Clicking Maximize toggles maximized state, sends Maximized(true), and disables edge resize.
    sim_time.set(sim_time.get() + 1.0);
    let max_pos = egui::pos2(800.0 - TITLEBAR_RESIZE_INSET - TITLEBAR_BUTTON_WIDTH * 1.5, 14.0);
    let max_cmds = click_at(&mut app, max_pos);
    assert!(max_cmds.contains(&egui::ViewportCommand::Maximized(true)));
    assert!(app.is_maximized);

    let corner = egui::pos2(798.0, 598.0);
    let _ = run_events(&mut app, vec![egui::Event::PointerMoved(corner)]);
    let max_resize_out = run_events(
        &mut app,
        vec![
            egui::Event::PointerMoved(corner),
            egui::Event::PointerButton {
                pos: corner,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: Modifiers::NONE,
            },
        ],
    );
    assert!(!root_viewport_cmds(&max_resize_out)
        .iter()
        .any(|c| matches!(c, egui::ViewportCommand::BeginResize(_))));
    let _ = run_events(
        &mut app,
        vec![egui::Event::PointerButton {
            pos: corner,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: Modifiers::NONE,
        }],
    );

    // Clicking Minimize sends Minimized(true).
    sim_time.set(sim_time.get() + 1.0);
    let min_pos = egui::pos2(800.0 - TITLEBAR_BUTTON_WIDTH * 2.5, 14.0);
    let min_cmds = click_at(&mut app, min_pos);
    assert!(min_cmds.contains(&egui::ViewportCommand::Minimized(true)));

    // Restore unmaximized state so edge resize is active, then press bottom-right corner.
    sim_time.set(sim_time.get() + 1.0);
    let _ = click_at(&mut app, egui::pos2(800.0 - TITLEBAR_BUTTON_WIDTH * 1.5, 14.0));
    assert!(!app.is_maximized);
    sim_time.set(sim_time.get() + 1.0);
    let _ = run_events(&mut app, vec![egui::Event::PointerMoved(corner)]);
    let resize_out = run_events(
        &mut app,
        vec![
            egui::Event::PointerMoved(corner),
            egui::Event::PointerButton {
                pos: corner,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: Modifiers::NONE,
            },
        ],
    );
    assert!(root_viewport_cmds(&resize_out)
        .contains(&egui::ViewportCommand::BeginResize(ResizeDirection::SouthEast)));
    let _ = run_events(
        &mut app,
        vec![egui::Event::PointerButton {
            pos: corner,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: Modifiers::NONE,
        }],
    );

    // Double-clicking the titlebar with the primary button toggles maximize.
    sim_time.set(sim_time.get() + 1.0);
    let dbl_pos = egui::pos2(240.0, 14.0);
    let _ = click_at(&mut app, dbl_pos);
    let dbl_cmds = click_at(&mut app, dbl_pos);
    assert!(dbl_cmds.contains(&egui::ViewportCommand::Maximized(true)));
    assert!(app.is_maximized);
    sim_time.set(sim_time.get() + 1.0);
    let _ = click_at(&mut app, egui::pos2(800.0 - TITLEBAR_BUTTON_WIDTH * 1.5, 14.0));
    assert!(!app.is_maximized);

    // Fullscreen hides the custom titlebar (clicking where Close sat emits nothing).
    sim_time.set(sim_time.get() + 1.0);
    app.is_fullscreen = true;
    let _ = run_events(&mut app, vec![]);
    let fs_cmds = click_at(&mut app, close_overlap_pos);
    assert!(!fs_cmds.contains(&egui::ViewportCommand::Close));
    app.is_fullscreen = false;
    let _ = run_events(&mut app, vec![]);

    // A floating modal touching the viewport edge prevents outer BeginResize hijacking.
    sim_time.set(sim_time.get() + 1.0);
    let modal_edge_pos = egui::pos2(2.0, 300.0);
    let run_with_edge_modal = |app: &mut ContraApp, events: Vec<egui::Event>| {
        let t = sim_time.get();
        sim_time.set(t + 0.02);
        ctx.run(
            egui::RawInput {
                time: Some(t),
                screen_rect: Some(screen),
                events,
                ..Default::default()
            },
            |ctx| {
                Window::new("Edge Modal")
                    .fixed_pos(egui::pos2(0.0, 260.0))
                    .fixed_size(egui::vec2(200.0, 120.0))
                    .show(ctx, |ui| {
                        ui.label("modal");
                    });
                app.update_ui(ctx);
            },
        )
    };
    // First frame registers the modal's Order::Middle layer bounds; second frame presses it.
    let _ = run_with_edge_modal(&mut app, vec![egui::Event::PointerMoved(modal_edge_pos)]);
    let modal_press_out = run_with_edge_modal(
        &mut app,
        vec![
            egui::Event::PointerMoved(modal_edge_pos),
            egui::Event::PointerButton {
                pos: modal_edge_pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: Modifiers::NONE,
            },
        ],
    );
    assert!(!root_viewport_cmds(&modal_press_out)
        .iter()
        .any(|c| matches!(c, egui::ViewportCommand::BeginResize(_))));
    let _ = run_events(
        &mut app,
        vec![egui::Event::PointerButton {
            pos: modal_edge_pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: Modifiers::NONE,
        }],
    );

    // Dragging on the titlebar sends StartDrag.
    sim_time.set(sim_time.get() + 1.0);
    let drag_start = egui::pos2(200.0, 14.0);
    let drag_end = egui::pos2(215.0, 14.0);
    let _ = run_events(&mut app, vec![egui::Event::PointerMoved(drag_start)]);
    let _ = run_events(
        &mut app,
        vec![
            egui::Event::PointerMoved(drag_start),
            egui::Event::PointerButton {
                pos: drag_start,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: Modifiers::NONE,
            },
        ],
    );
    let drag_out = run_events(&mut app, vec![egui::Event::PointerMoved(drag_end)]);
    assert!(root_viewport_cmds(&drag_out).contains(&egui::ViewportCommand::StartDrag));
}

#[test]
fn git_log_amend_draft_prompts_before_closing_tab_or_window() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = egui::Context::default();
    let mut app = ContraApp::new(
        &ctx,
        LaunchTarget::GitLog {
            repo_root: dir.path().to_path_buf(),
            subdir: None,
        },
        test_loaded_settings(),
        1.0,
    );

    let collect_texts = |shapes: &[egui::epaint::ClippedShape]| -> Vec<String> {
        fn visit(shape: &egui::epaint::Shape, out: &mut Vec<String>) {
            match shape {
                egui::epaint::Shape::Text(t) => out.push(t.galley.text().to_owned()),
                egui::epaint::Shape::Vec(v) => v.iter().for_each(|s| visit(s, out)),
                _ => {}
            }
        }
        let mut texts = Vec::new();
        for c in shapes {
            visit(&c.shape, &mut texts);
        }
        texts
    };

    // Clean Amend modal does not count as unsaved.
    if let Tab::GitLog(log_tab) = &mut app.tabs[0].kind {
        log_tab.open_test_amend_modal(false);
    }
    assert!(!app.tabs[0].kind.has_unsaved());

    // Edited Amend modal counts as unsaved and intercepts window close.
    if let Tab::GitLog(log_tab) = &mut app.tabs[0].kind {
        log_tab.open_test_amend_modal(true);
    }
    assert!(app.tabs[0].kind.has_unsaved());

    let mut close_input = egui::RawInput::default();
    close_input
        .viewports
        .entry(egui::ViewportId::ROOT)
        .or_default()
        .events
        .push(egui::ViewportEvent::Close);
    let out = ctx.run(close_input, |ctx| app.update_ui(ctx));
    let root_cmds = &out
        .viewport_output
        .get(&egui::ViewportId::ROOT)
        .unwrap()
        .commands;
    assert!(
        root_cmds.contains(&egui::ViewportCommand::CancelClose),
        "closing window with unsaved Amend draft must cancel close"
    );
    assert!(app.pending_quit);
    // Second frame paints the newly opened confirmation window after egui's sizing pass.
    let quit_out = ctx.run(egui::RawInput::default(), |ctx| app.update_ui(ctx));
    let texts = collect_texts(&quit_out.shapes);
    assert!(
        texts.iter().any(|t| t == "Discard & Quit"),
        "expected Discard & Quit button, got {texts:?}"
    );
    assert!(
        !texts.iter().any(|t| t == "Save All & Quit"),
        "Amend-only quit dialog must not offer Save All & Quit"
    );

    // Cancel quit, then test closing just the GitLog tab.
    app.pending_quit = false;
    app.request_close_tab(&ctx, 0);
    assert_eq!(app.pending_close_id, Some(app.tabs[0].id));
    let _ = ctx.run(egui::RawInput::default(), |ctx| app.update_ui(ctx));
    let tab_close_out = ctx.run(egui::RawInput::default(), |ctx| app.update_ui(ctx));
    let tab_texts = collect_texts(&tab_close_out.shapes);
    assert!(
        tab_texts.iter().any(|t| t == "Discard & Close"),
        "expected Discard & Close button, got {tab_texts:?}"
    );
    assert!(
        !tab_texts.iter().any(|t| t == "Save & Close"),
        "GitLog tab close dialog must not offer Save & Close"
    );
}

#[test]
fn from_cli_defaults_to_git_log_for_repo_cwd_and_dirs_while_preserving_file_and_multi_path_diffs() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let st = std::process::Command::new("git")
        .current_dir(root)
        .args(["init", "-q"])
        .status()
        .unwrap();
    assert!(st.success());
    let canon_root = root.canonicalize().unwrap();
    let subdir = root.join("src").join("nested");
    let other_dir = root.join("other");
    std::fs::create_dir_all(&subdir).unwrap();
    std::fs::create_dir_all(&other_dir).unwrap();
    let file_a = subdir.join("a.rs");
    let file_b = subdir.join("b.rs");
    let file_c = subdir.join("c.rs");
    std::fs::write(&file_a, "a\n").unwrap();
    std::fs::write(&file_b, "b\n").unwrap();
    std::fs::write(&file_c, "c\n").unwrap();

    let non_repo = tempfile::tempdir().unwrap();

    // 0 args outside a git repo (and inside `.git`) falls back to the empty launcher,
    // while `-L`/`-o` without file paths is rejected regardless of cwd.
    assert!(matches!(
        LaunchTarget::from_cli_with_cwd(vec![], vec![], None, Some(non_repo.path())).unwrap(),
        LaunchTarget::Empty
    ));
    assert!(matches!(
        LaunchTarget::from_cli_with_cwd(vec![], vec![], None, Some(&root.join(".git"))).unwrap(),
        LaunchTarget::Empty
    ));
    assert!(LaunchTarget::from_cli_with_cwd(
        vec![],
        vec!["L".into()],
        None,
        Some(non_repo.path()),
    )
    .is_err());
    assert!(LaunchTarget::from_cli_with_cwd(
        vec![],
        vec![],
        Some(file_a.clone()),
        Some(non_repo.path()),
    )
    .is_err());

    // 0 args inside a git repo (including nested subdirectories) opens Git log at repo root.
    match LaunchTarget::from_cli_with_cwd(vec![], vec![], None, Some(root)).unwrap() {
        LaunchTarget::GitLog { repo_root, subdir } => {
            assert_eq!(repo_root, canon_root);
            assert_eq!(subdir, None);
        }
        other => panic!("expected GitLog at repo root, got {other:?}"),
    }
    match LaunchTarget::from_cli_with_cwd(vec![], vec![], None, Some(&subdir)).unwrap() {
        LaunchTarget::GitLog { repo_root, subdir } => {
            assert_eq!(repo_root, canon_root);
            assert_eq!(subdir, None);
        }
        other => panic!("expected 0-arg GitLog to target repo root, got {other:?}"),
    }
    assert!(
        LaunchTarget::from_cli_with_cwd(vec![], vec!["L".into()], None, Some(&subdir)).is_err()
    );
    assert!(
        LaunchTarget::from_cli_with_cwd(vec![], vec![], Some(file_a.clone()), Some(&subdir))
            .is_err()
    );

    // 1 directory arg opens Git log scoped to that directory (repo root -> None, subdir -> Some).
    match LaunchTarget::from_cli_with_cwd(vec![root.to_path_buf()], vec![], None, None).unwrap()
    {
        LaunchTarget::GitLog { repo_root, subdir } => {
            assert_eq!(repo_root, canon_root);
            assert_eq!(subdir, None);
        }
        other => panic!("expected GitLog at repo root, got {other:?}"),
    }
    let dot_path = subdir.join(".");
    match LaunchTarget::from_cli_with_cwd(vec![dot_path], vec![], None, None).unwrap() {
        LaunchTarget::GitLog {
            repo_root,
            subdir: Some(rel),
        } => {
            assert_eq!(repo_root, canon_root);
            assert_eq!(rel, PathBuf::from("src/nested"));
        }
        other => panic!("expected GitLog with subdir src/nested, got {other:?}"),
    }
    let rel_parent = subdir.join("..").join("nested");
    match LaunchTarget::from_cli_with_cwd(vec![rel_parent], vec![], None, None).unwrap() {
        LaunchTarget::GitLog {
            repo_root,
            subdir: Some(rel),
        } => {
            assert_eq!(repo_root, canon_root);
            assert_eq!(rel, PathBuf::from("src/nested"));
        }
        other => panic!("expected GitLog with subdir src/nested, got {other:?}"),
    }
    assert!(LaunchTarget::from_cli_with_cwd(
        vec![subdir.clone()],
        vec!["L".into()],
        None,
        None,
    )
    .is_err());
    assert!(LaunchTarget::from_cli_with_cwd(
        vec![non_repo.path().to_path_buf()],
        vec![],
        None,
        None,
    )
    .is_err());

    // 1 file arg inside a git repo opens a HEAD vs. working-tree file diff.
    match LaunchTarget::from_cli_with_cwd(
        vec![file_a.clone()],
        vec!["Worktree".into()],
        None,
        None,
    )
    .unwrap()
    {
        LaunchTarget::GitFile {
            repo_root,
            rel_path,
            abs_path,
            left_label,
            right_label,
        } => {
            assert_eq!(repo_root, canon_root);
            assert_eq!(rel_path, PathBuf::from("src/nested/a.rs"));
            assert_eq!(abs_path, file_a);
            assert_eq!(left_label, None);
            assert_eq!(right_label.as_deref(), Some("Worktree"));
        }
        other => panic!("expected GitFile for single file arg, got {other:?}"),
    }

    // Two positional `-L` labels map to left (HEAD) and right (Worktree) panes,
    // while `-o` or >2 labels on a single-file Git diff are rejected.
    match LaunchTarget::from_cli_with_cwd(
        vec![file_a.clone()],
        vec!["HEAD-custom".into(), "WT-custom".into()],
        None,
        None,
    )
    .unwrap()
    {
        LaunchTarget::GitFile {
            left_label,
            right_label,
            ..
        } => {
            assert_eq!(left_label.as_deref(), Some("HEAD-custom"));
            assert_eq!(right_label.as_deref(), Some("WT-custom"));
            let (_, specs) = build_git_file_pane_specs(
                &canon_root,
                Path::new("src/nested/a.rs"),
                &file_a,
                left_label.as_deref(),
                right_label.as_deref(),
            );
            assert_eq!(specs[0].label, "HEAD-custom");
            assert_eq!(specs[1].label, "WT-custom");
        }
        other => panic!("expected GitFile, got {other:?}"),
    }
    assert!(LaunchTarget::from_cli_with_cwd(
        vec![file_a.clone()],
        vec![],
        Some(file_b.clone()),
        None,
    )
    .is_err());
    assert!(LaunchTarget::from_cli_with_cwd(
        vec![file_a.clone()],
        vec!["1".into(), "2".into(), "3".into()],
        None,
        None,
    )
    .is_err());

    // Direct Git Log helper rejects non-directory paths.
    assert!(LaunchTarget::git_log_for_dir(&file_a).is_err());

    // 2-way and 3-way paths inside a git repo remain direct file/directory comparisons.
    assert!(matches!(
        LaunchTarget::from_cli_with_cwd(
            vec![file_a.clone(), file_b.clone()],
            vec!["a".into(), "b".into()],
            None,
            Some(&subdir),
        )
        .unwrap(),
        LaunchTarget::Files { paths, .. } if paths.len() == 2
    ));
    assert!(matches!(
        LaunchTarget::from_cli_with_cwd(
            vec![subdir.clone(), other_dir.clone()],
            vec![],
            None,
            Some(&subdir),
        )
        .unwrap(),
        LaunchTarget::Dirs { .. }
    ));
    // 2-dir mode rejects `-L` and `-o`, and file comparisons reject directory `-o` targets.
    assert!(LaunchTarget::from_cli_with_cwd(
        vec![subdir.clone(), other_dir.clone()],
        vec!["L".into()],
        None,
        Some(&subdir),
    )
    .is_err());
    assert!(LaunchTarget::from_cli_with_cwd(
        vec![subdir.clone(), other_dir.clone()],
        vec![],
        Some(file_a.clone()),
        Some(&subdir),
    )
    .is_err());
    assert!(LaunchTarget::from_cli_with_cwd(
        vec![file_a.clone(), file_b.clone()],
        vec![],
        Some(other_dir.clone()),
        Some(&subdir),
    )
    .is_err());
    assert!(matches!(
        LaunchTarget::from_cli_with_cwd(
            vec![file_a.clone(), file_b.clone(), file_c.clone()],
            vec!["L".into(), "B".into(), "R".into()],
            Some(file_b.clone()),
            Some(&subdir),
        )
        .unwrap(),
        LaunchTarget::Files { paths, .. } if paths.len() == 3
    ));

    // Also verify `repo_relative_path` directly with a canonicalized subdir path.
    let canon_sub = subdir.canonicalize().unwrap();
    assert_eq!(
        repo_relative_path(&canon_root, &canon_sub).unwrap(),
        PathBuf::from("src/nested")
    );
}

#[test]
fn active_git_mutation_blocks_tab_and_window_close_until_finished() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = egui::Context::default();
    let mut app = ContraApp::new(
        &ctx,
        LaunchTarget::GitLog {
            repo_root: dir.path().to_path_buf(),
            subdir: None,
        },
        test_loaded_settings(),
        1.0,
    );
    let tx = match &mut app.tabs[0].kind {
        Tab::GitLog(log_tab) => log_tab.start_test_in_flight_mutation(),
        other => panic!("expected GitLog tab, got {:?}", other.title()),
    };

    // Attempting to close the tab while mutating keeps the tab open and allow_close false.
    let _ = ctx.run(egui::RawInput::default(), |ctx| {
        app.request_close_tab(ctx, 0);
    });
    assert_eq!(app.tabs.len(), 1);
    assert!(!app.allow_close);

    // OS window close (`ViewportEvent::Close`) is cancelled with `ViewportCommand::CancelClose`.
    let mut close_input = egui::RawInput::default();
    close_input
        .viewports
        .entry(egui::ViewportId::ROOT)
        .or_default()
        .events
        .push(egui::ViewportEvent::Close);
    let close_out = ctx.run(close_input, |ctx| {
        app.update_ui(ctx);
    });
    let cmds = &close_out
        .platform_output
        .commands;
    let _ = cmds;
    let vp_cmds = &close_out
        .viewport_output
        .get(&egui::ViewportId::ROOT)
        .unwrap()
        .commands;
    assert!(vp_cmds.contains(&egui::ViewportCommand::CancelClose));
    assert!(!app.allow_close);
    assert!(!app.pending_quit);

    // Once the mutation finishes cleanly, closing succeeds immediately without an intermediate UI frame.
    tx.send(crate::git_log::GitLogMutationEvent::Finished(
        crate::git_log::GitLogMutationOutcome::Succeeded {
            summary: "done".into(),
            has_warnings: false,
        },
    ))
    .unwrap();
    let _ = ctx.run(egui::RawInput::default(), |ctx| {
        app.request_close_tab(ctx, 0);
    });
    assert!(app.allow_close);
}

#[test]
fn active_dir_mutation_blocks_tab_and_window_close_until_finished() {
    let left = tempfile::tempdir().unwrap();
    let right = tempfile::tempdir().unwrap();
    let ctx = egui::Context::default();
    let mut app = ContraApp::new(
        &ctx,
        LaunchTarget::Dirs {
            left: left.path().to_path_buf(),
            right: right.path().to_path_buf(),
        },
        test_loaded_settings(),
        1.0,
    );
    let tx = match &mut app.tabs[0].kind {
        Tab::DirDiff(dir_tab) => dir_tab.start_test_in_flight_action(),
        other => panic!("expected DirDiff tab, got {:?}", other.title()),
    };

    let _ = ctx.run(egui::RawInput::default(), |ctx| {
        app.request_close_tab(ctx, 0);
    });
    assert_eq!(app.tabs.len(), 1);
    assert!(!app.allow_close);

    let mut close_input = egui::RawInput::default();
    close_input
        .viewports
        .entry(egui::ViewportId::ROOT)
        .or_default()
        .events
        .push(egui::ViewportEvent::Close);
    let close_out = ctx.run(close_input, |ctx| {
        app.update_ui(ctx);
    });
    let vp_cmds = &close_out
        .viewport_output
        .get(&egui::ViewportId::ROOT)
        .unwrap()
        .commands;
    assert!(vp_cmds.contains(&egui::ViewportCommand::CancelClose));
    assert!(!app.allow_close);

    tx.send(crate::dir_view::DirActionOutcome {
        status_message: "Copied".into(),
        rescan: false,
    })
    .unwrap();
    let _ = ctx.run(egui::RawInput::default(), |ctx| {
        app.request_close_tab(ctx, 0);
    });
    assert!(app.allow_close);
}

#[test]
fn background_editor_ignores_typing_while_settings_is_open() {
    let dir = tempfile::tempdir().unwrap();
    let left = dir.path().join("left.txt");
    let right = dir.path().join("right.txt");
    std::fs::write(&left, "hello\n").unwrap();
    std::fs::write(&right, "world\n").unwrap();

    let ctx = egui::Context::default();
    let mut app = ContraApp::new(
        &ctx,
        LaunchTarget::Files {
            paths: vec![left, right],
            labels: vec![],
            output: None,
        },
        test_loaded_settings(),
        1.0,
    );
    // Render once so the editor pane is mounted and focused, then open Settings.
    let _ = ctx.run(egui::RawInput::default(), |ctx| {
        app.update_ui(ctx);
    });
    app.settings_dialog.open();

    let mut input = egui::RawInput::default();
    input.events.push(egui::Event::Text("SHOULD_NOT_TYPE".into()));
    let _ = ctx.run(input, |ctx| {
        app.update_ui(ctx);
    });

    let Tab::FileDiff(file_tab) = &app.tabs[0].kind else {
        panic!("expected FileDiff tab");
    };
    assert!(
        !file_tab.has_unsaved_changes(),
        "background editor must not receive typing while Settings dialog is open"
    );
}

fn shapes_contain_text(shapes: &[egui::epaint::ClippedShape]) -> bool {
    fn has_text(shape: &egui::epaint::Shape) -> bool {
        match shape {
            egui::epaint::Shape::Text(_) => true,
            egui::epaint::Shape::Vec(inner) => inner.iter().any(has_text),
            _ => false,
        }
    }
    shapes.iter().any(|cs| has_text(&cs.shape))
}

fn shapes_contain_rect(shapes: &[egui::epaint::ClippedShape]) -> bool {
    fn has_rect(shape: &egui::epaint::Shape) -> bool {
        match shape {
            egui::epaint::Shape::Rect(_) => true,
            egui::epaint::Shape::Vec(inner) => inner.iter().any(has_rect),
            _ => false,
        }
    }
    shapes.iter().any(|cs| has_rect(&cs.shape))
}

fn bundled_test_face() -> crate::fonts::LoadedFontFace {
    let data = egui::FontDefinitions::default()
        .font_data
        .into_values()
        .next()
        .expect("egui default_fonts feature provides bundled font data");
    crate::fonts::LoadedFontFace {
        path: PathBuf::from("/test/bundled.ttf"),
        index: 0,
        data,
    }
}

#[test]
fn poll_startup_fonts_skips_slot_changed_by_user() {
    let ctx = egui::Context::default();
    let mut settings = test_loaded_settings();
    *settings.settings.font_family_mut(FontSlot::Editor) = Some("OriginalMono".into());
    let mut app = ContraApp::new(&ctx, LaunchTarget::Empty, settings, 1.0);

    let (tx, rx) = std::sync::mpsc::channel();
    app.startup_fonts_rx = Some(rx);
    app.awaiting_startup_fonts = true;
    // Simulate the user changing the editor font slot before startup font I/O completes.
    *app.settings.font_family_mut(FontSlot::Editor) = Some("UserPickedMono".into());
    let gen_before = app.font_generation;

    tx.send(crate::fonts::StartupFontEvent::Slots([
        Some((
            "OriginalMono".into(),
            Err("stale startup error should be ignored".into()),
        )),
        None,
        None,
    ]))
    .unwrap();
    app.poll_startup_fonts(&ctx, true);
    assert!(!app.awaiting_startup_fonts);
    assert!(app.startup_fonts_rx.is_some());
    assert_eq!(app.font_generation, gen_before);

    tx.send(crate::fonts::StartupFontEvent::Fallback(None))
        .unwrap();
    app.poll_startup_fonts(&ctx, true);
    assert!(app.startup_fonts_rx.is_none());
    assert_eq!(app.font_generation, gen_before);
}

#[test]
fn startup_fonts_suppress_text_while_drawing_chrome_and_hold_midframe_apply() {
    let dir = tempfile::tempdir().unwrap();
    let f1 = dir.path().join("left.txt");
    let f2 = dir.path().join("right.txt");
    std::fs::write(&f1, "alpha\n").unwrap();
    std::fs::write(&f2, "beta\n").unwrap();

    let ctx = egui::Context::default();
    let mut settings = test_loaded_settings();
    *settings.settings.font_family_mut(FontSlot::Editor) = Some("CustomMono".into());

    let (tx, rx) = std::sync::mpsc::channel();
    let mut prefetch = StartupPrefetch::empty();
    prefetch.fonts = Some(rx);
    let mut app = ContraApp::new_with_prefetch(
        &ctx,
        LaunchTarget::Files {
            paths: vec![f1, f2],
            labels: Vec::new(),
            output: None,
        },
        settings,
        1.0,
        prefetch,
    )
    .with_custom_titlebar(true);
    assert!(app.is_waiting_for_startup_fonts());

    // Frame 0: fonts still loading -> chrome/panels draw with zero text.
    let out0 = ctx.run(egui::RawInput::default(), |ctx| app.update_ui(ctx));
    assert!(
        !shapes_contain_text(&out0.shapes),
        "must not render text while startup custom fonts are still loading"
    );
    assert!(
        shapes_contain_rect(&out0.shapes),
        "should still draw window frame, tab bar, and panel chrome while fonts load"
    );

    // Send custom slot font mid-lifecycle (without raw_input_hook) so poll runs
    // after `begin_pass`: `ctx.set_fonts` takes effect on the *next* pass, so
    // this pass must still suppress text and request a repaint.
    tx.send(crate::fonts::StartupFontEvent::Slots([
        Some(("CustomMono".into(), Ok(bundled_test_face()))),
        None,
        None,
    ]))
    .unwrap();
    let out1 = ctx.run(egui::RawInput::default(), |ctx| app.update_ui(ctx));
    assert!(!app.awaiting_startup_fonts);
    assert!(app.pending_font_apply);
    assert!(
        !shapes_contain_text(&out1.shapes),
        "must hold text for one pass when fonts arrive after begin_pass"
    );

    // Next pass: `begin_pass` has applied the new font atlas, so text renders now.
    let out2 = ctx.run(egui::RawInput::default(), |ctx| app.update_ui(ctx));
    assert!(!app.is_waiting_for_startup_fonts());
    assert!(
        shapes_contain_text(&out2.shapes),
        "text should render once custom startup fonts are active"
    );
}

#[test]
fn startup_fonts_arriving_in_raw_input_hook_render_text_same_frame() {
    use eframe::App as _;

    let ctx = egui::Context::default();
    let mut settings = test_loaded_settings();
    *settings.settings.font_family_mut(FontSlot::Ui) = Some("CustomUi".into());

    let (tx, rx) = std::sync::mpsc::channel();
    let mut prefetch = StartupPrefetch::empty();
    prefetch.fonts = Some(rx);
    let mut app = ContraApp::new_with_prefetch(&ctx, LaunchTarget::Empty, settings, 1.0, prefetch);
    assert!(app.is_waiting_for_startup_fonts());

    tx.send(crate::fonts::StartupFontEvent::Slots([
        None,
        None,
        Some(("CustomUi".into(), Ok(bundled_test_face()))),
    ]))
    .unwrap();

    // `eframe` invokes `raw_input_hook` right before `ctx.begin_pass`, so fonts
    // installed there take effect on the very same frame without an extra hold.
    let mut raw_input = egui::RawInput::default();
    app.raw_input_hook(&ctx, &mut raw_input);
    assert!(!app.is_waiting_for_startup_fonts());
    let out = ctx.run(raw_input, |ctx| app.update_ui(ctx));
    assert!(shapes_contain_text(&out.shapes));
}

#[test]
fn startup_without_custom_fonts_renders_text_immediately() {
    let ctx = egui::Context::default();
    let settings = test_loaded_settings();
    let (_tx, rx) = std::sync::mpsc::channel();
    let mut prefetch = StartupPrefetch::empty();
    prefetch.fonts = Some(rx);

    let mut app = ContraApp::new_with_prefetch(&ctx, LaunchTarget::Empty, settings, 1.0, prefetch);
    assert!(!app.is_waiting_for_startup_fonts());
    let out = ctx.run(egui::RawInput::default(), |ctx| app.update_ui(ctx));
    assert!(shapes_contain_text(&out.shapes));
}

#[test]
fn startup_fonts_disconnect_unblocks_text_rendering() {
    let ctx = egui::Context::default();
    let mut settings = test_loaded_settings();
    *settings.settings.font_family_mut(FontSlot::Tree) = Some("CustomTree".into());

    let (tx, rx) = std::sync::mpsc::channel();
    let mut prefetch = StartupPrefetch::empty();
    prefetch.fonts = Some(rx);
    let mut app = ContraApp::new_with_prefetch(&ctx, LaunchTarget::Empty, settings, 1.0, prefetch);
    assert!(app.is_waiting_for_startup_fonts());

    drop(tx);
    let out = ctx.run(egui::RawInput::default(), |ctx| app.update_ui(ctx));
    assert!(!app.is_waiting_for_startup_fonts());
    assert!(shapes_contain_text(&out.shapes));
}

#[test]
fn git_log_loading_chrome_draws_panels_without_text_or_mutating_preview_height() {
    use eframe::App as _;

    let dir = tempfile::tempdir().unwrap();
    let ctx = egui::Context::default();
    let mut settings = test_loaded_settings();
    *settings.settings.font_family_mut(FontSlot::Tree) = Some("CustomTree".into());
    settings.settings.git_log_preview_height = 345.0;

    let (tx, rx) = std::sync::mpsc::channel();
    let mut prefetch = StartupPrefetch::empty();
    prefetch.fonts = Some(rx);
    let mut app = ContraApp::new_with_prefetch(
        &ctx,
        LaunchTarget::GitLog {
            repo_root: dir.path().to_path_buf(),
            subdir: None,
        },
        settings,
        1.0,
        prefetch,
    );
    assert!(app.is_waiting_for_startup_fonts());

    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 800.0));
    let raw_with_screen = || egui::RawInput {
        screen_rect: Some(screen),
        ..Default::default()
    };

    // Loading frame: zero text, preview panel chrome drawn at persisted height.
    let out_loading = ctx.run(raw_with_screen(), |ctx| app.update_ui(ctx));
    assert!(
        !shapes_contain_text(&out_loading.shapes),
        "GitLog loading chrome must not emit text shapes while startup fonts load"
    );
    assert!(
        shapes_contain_rect(&out_loading.shapes),
        "GitLog loading chrome should still render panel backgrounds"
    );
    assert_eq!(app.settings.git_log_preview_height, 345.0);

    // Transition to the real view once custom slot fonts arrive.
    tx.send(crate::fonts::StartupFontEvent::Slots([
        None,
        Some(("CustomTree".into(), Ok(bundled_test_face()))),
        None,
    ]))
    .unwrap();
    let mut raw1 = raw_with_screen();
    app.raw_input_hook(&ctx, &mut raw1);
    let out1 = ctx.run(raw1, |ctx| app.update_ui(ctx));
    assert!(
        shapes_contain_text(&out1.shapes),
        "real GitLog view should render text once custom fonts arrive"
    );
    // Second real frame ensures `TopBottomPanel::bottom` did not collapse from
    // cached PanelState and overwrite `git_log_preview_height` with MIN (80.0).
    let mut raw2 = raw_with_screen();
    app.raw_input_hook(&ctx, &mut raw2);
    let _ = ctx.run(raw2, |ctx| app.update_ui(ctx));
    assert!(
        (app.settings.git_log_preview_height - 345.0).abs() <= 2.0,
        "persisted git_log_preview_height should stay near 345.0 after loading transition, got {}",
        app.settings.git_log_preview_height
    );
}

#[test]
fn startup_fonts_slot_errors_and_late_fallback_do_not_reblock_text() {
    let ctx = egui::Context::default();
    let mut settings = test_loaded_settings();
    *settings.settings.font_family_mut(FontSlot::Editor) = Some("MissingMono".into());

    let (tx, rx) = std::sync::mpsc::channel();
    let mut prefetch = StartupPrefetch::empty();
    prefetch.fonts = Some(rx);
    let mut app = ContraApp::new_with_prefetch(&ctx, LaunchTarget::Empty, settings, 1.0, prefetch);
    assert!(app.is_waiting_for_startup_fonts());

    // All configured slots fail -> text unblocks immediately without pending_font_apply.
    tx.send(crate::fonts::StartupFontEvent::Slots([
        Some(("MissingMono".into(), Err("font not found".into()))),
        None,
        None,
    ]))
    .unwrap();
    let out_err = ctx.run(egui::RawInput::default(), |ctx| app.update_ui(ctx));
    assert!(!app.awaiting_startup_fonts);
    assert!(!app.pending_font_apply);
    assert!(shapes_contain_text(&out_err.shapes));
    assert_eq!(
        app.settings_dialog.font_error(FontSlot::Editor),
        Some("font not found")
    );

    // Late CJK fallback arrives during update_ui -> installs fallback and closes rx,
    // without re-blocking text rendering for a frame.
    let gen_before = app.font_generation;
    tx.send(crate::fonts::StartupFontEvent::Fallback(Some(
        bundled_test_face(),
    )))
    .unwrap();
    let out_fb = ctx.run(egui::RawInput::default(), |ctx| app.update_ui(ctx));
    assert!(app.startup_fonts_rx.is_none());
    assert_eq!(app.font_generation, gen_before.wrapping_add(1));
    assert!(!app.pending_font_apply);
    assert!(shapes_contain_text(&out_fb.shapes));
}

#[test]
fn close_request_while_waiting_for_startup_fonts_is_not_cancelled() {
    let ctx = egui::Context::default();
    let mut settings = test_loaded_settings();
    *settings.settings.font_family_mut(FontSlot::Ui) = Some("CustomUi".into());

    let (_tx, rx) = std::sync::mpsc::channel();
    let mut prefetch = StartupPrefetch::empty();
    prefetch.fonts = Some(rx);
    let mut app = ContraApp::new_with_prefetch(&ctx, LaunchTarget::Empty, settings, 1.0, prefetch);
    assert!(app.is_waiting_for_startup_fonts());

    let mut raw = egui::RawInput::default();
    raw.viewports
        .entry(egui::ViewportId::ROOT)
        .or_default()
        .events
        .push(egui::ViewportEvent::Close);
    let out = ctx.run(raw, |ctx| app.update_ui(ctx));
    let cancelled = out
        .viewport_output
        .get(&egui::ViewportId::ROOT)
        .is_some_and(|vp| {
            vp.commands
                .iter()
                .any(|c| matches!(c, egui::ViewportCommand::CancelClose))
        });
    assert!(
        !cancelled,
        "closing a clean window while startup fonts load must not be cancelled"
    );
}

#[test]
fn launcher_mode_button_enter_does_not_also_submit_compare() {
    let dir = tempfile::tempdir().unwrap();
    let f1 = dir.path().join("a.txt");
    let f2 = dir.path().join("b.txt");
    std::fs::write(&f1, "a\n").unwrap();
    std::fs::write(&f2, "b\n").unwrap();

    let ctx = egui::Context::default();
    let mut state = LauncherState {
        mode: LauncherMode::TwoWayFile,
        path_a: f1.display().to_string(),
        path_b: f2.display().to_string(),
        ..LauncherState::default()
    };

    // First frame to lay out the launcher widgets.
    let mut recent = Vec::new();
    let _ = ctx.run(egui::RawInput::default(), |ctx| {
        egui::CentralPanel::default().show(ctx, |ui| {
            let _ = show_launcher(ui, &mut state, &mut recent, true);
        });
    });

    // Press Tab twice to focus the second mode button ("3-Way File"), then press Enter.
    let mut submitted = None;
    for _ in 0..2 {
        let _ = ctx.run(
            egui::RawInput {
                events: vec![egui::Event::Key {
                    key: Key::Tab,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: Modifiers::NONE,
                }],
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    submitted = show_launcher(ui, &mut state, &mut recent, true);
                });
            },
        );
        assert!(submitted.is_none());
    }
    let _ = ctx.run(
        egui::RawInput {
            events: vec![egui::Event::Key {
                key: Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            }],
            ..Default::default()
        },
        |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                submitted = show_launcher(ui, &mut state, &mut recent, true);
            });
        },
    );
    assert_eq!(state.mode, LauncherMode::ThreeWayFile);
    assert!(
        submitted.is_none(),
        "pressing Enter on a launcher mode button must switch modes without also submitting Compare"
    );
}

#[test]
fn alt_drag_resize_direction_maps_3x3_grid_boundaries_and_center_quadrants() {
    use egui::viewport::ResizeDirection;

    let rect = egui::Rect::from_min_size(egui::pos2(100.0, 50.0), egui::vec2(900.0, 600.0));
    let at = |fx: f32, fy: f32| {
        alt_drag_resize_direction(
            rect,
            egui::pos2(
                rect.left() + rect.width() * fx,
                rect.top() + rect.height() * fy,
            ),
        )
    };

    // Outer 8 cells of the 3x3 grid.
    assert_eq!(at(0.1, 0.1), ResizeDirection::NorthWest);
    assert_eq!(at(0.5, 0.1), ResizeDirection::North);
    assert_eq!(at(0.9, 0.1), ResizeDirection::NorthEast);
    assert_eq!(at(0.1, 0.5), ResizeDirection::West);
    assert_eq!(at(0.9, 0.5), ResizeDirection::East);
    assert_eq!(at(0.1, 0.9), ResizeDirection::SouthWest);
    assert_eq!(at(0.5, 0.9), ResizeDirection::South);
    assert_eq!(at(0.9, 0.9), ResizeDirection::SouthEast);

    // Exact 1/3 and 2/3 boundaries belong to the middle band (matching xaltdrag).
    assert_eq!(
        alt_drag_resize_direction(rect, egui::pos2(400.0, 100.0)),
        ResizeDirection::North
    );
    assert_eq!(
        alt_drag_resize_direction(rect, egui::pos2(700.0, 100.0)),
        ResizeDirection::North
    );
    assert_eq!(
        alt_drag_resize_direction(rect, egui::pos2(150.0, 250.0)),
        ResizeDirection::West
    );
    assert_eq!(
        alt_drag_resize_direction(rect, egui::pos2(150.0, 450.0)),
        ResizeDirection::West
    );

    // Center cell maps to nearest corner, including midline ties.
    assert_eq!(at(0.4, 0.4), ResizeDirection::NorthWest);
    assert_eq!(at(0.6, 0.4), ResizeDirection::NorthEast);
    assert_eq!(at(0.4, 0.6), ResizeDirection::SouthWest);
    assert_eq!(at(0.6, 0.6), ResizeDirection::SouthEast);
    assert_eq!(at(0.5, 0.4), ResizeDirection::NorthEast);
    assert_eq!(at(0.4, 0.5), ResizeDirection::SouthWest);
    assert_eq!(at(0.5, 0.5), ResizeDirection::SouthEast);

    // Out-of-rect coordinates clamp naturally to outer edges/corners.
    assert_eq!(at(-0.2, -0.2), ResizeDirection::NorthWest);
    assert_eq!(at(1.2, 1.2), ResizeDirection::SouthEast);

    // Degenerate rect or non-finite coordinates fall back to SouthEast.
    assert_eq!(
        alt_drag_resize_direction(egui::Rect::ZERO, egui::pos2(0.0, 0.0)),
        ResizeDirection::SouthEast
    );
    assert_eq!(
        alt_drag_resize_direction(rect, egui::pos2(f32::NAN, 100.0)),
        ResizeDirection::SouthEast
    );
}

struct AltDragHarness {
    ctx: egui::Context,
    app: ContraApp,
    screen: egui::Rect,
    sim_time: f64,
}

impl AltDragHarness {
    fn new(alt_drag: bool, custom_titlebar: bool) -> Self {
        let ctx = egui::Context::default();
        let app = ContraApp::new(&ctx, LaunchTarget::Empty, test_loaded_settings(), 1.0)
            .with_alt_drag(alt_drag)
            .with_custom_titlebar(custom_titlebar);
        let mut harness = Self {
            ctx,
            app,
            screen: egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(900.0, 600.0)),
            sim_time: 0.0,
        };
        let _ = harness.run_events(vec![]);
        harness
    }

    fn run_raw(&mut self, mut raw: egui::RawInput) -> egui::FullOutput {
        self.sim_time += 0.02;
        raw.time = Some(self.sim_time);
        raw.screen_rect.get_or_insert(self.screen);
        self.app.preprocess_raw_input(&self.ctx, &mut raw);
        self.ctx.run(raw, |ctx| self.app.update_ui(ctx))
    }

    fn run_events(&mut self, events: Vec<egui::Event>) -> egui::FullOutput {
        self.run_raw(egui::RawInput {
            events,
            ..Default::default()
        })
    }

    fn run_events_with_viewport(
        &mut self,
        events: Vec<egui::Event>,
        fullscreen: Option<bool>,
        maximized: Option<bool>,
    ) -> egui::FullOutput {
        let mut raw = egui::RawInput {
            events,
            ..Default::default()
        };
        let vp = raw.viewports.entry(egui::ViewportId::ROOT).or_default();
        vp.fullscreen = fullscreen;
        vp.maximized = maximized;
        self.run_raw(raw)
    }

    fn run_events_with_focus(
        &mut self,
        events: Vec<egui::Event>,
        focused: bool,
        modifiers: Modifiers,
    ) -> egui::FullOutput {
        let mut raw = egui::RawInput {
            events,
            focused,
            modifiers,
            ..Default::default()
        };
        raw.viewports
            .entry(egui::ViewportId::ROOT)
            .or_default()
            .focused = Some(focused);
        self.run_raw(raw)
    }

    fn root_cmds(out: &egui::FullOutput) -> Vec<egui::ViewportCommand> {
        out.viewport_output
            .get(&egui::ViewportId::ROOT)
            .map(|v| v.commands.clone())
            .unwrap_or_default()
    }
}

fn pointer_btn(
    pos: egui::Pos2,
    button: egui::PointerButton,
    pressed: bool,
    modifiers: Modifiers,
) -> egui::Event {
    egui::Event::PointerButton {
        pos,
        button,
        pressed,
        modifiers,
    }
}

#[test]
fn alt_drag_disabled_by_default_and_ignores_non_root_viewports() {
    let mut disabled = AltDragHarness::new(false, false);
    let out = disabled.run_events(vec![pointer_btn(
        egui::pos2(450.0, 300.0),
        egui::PointerButton::Primary,
        true,
        Modifiers::ALT,
    )]);
    assert!(!AltDragHarness::root_cmds(&out).contains(&egui::ViewportCommand::StartDrag));
    assert!(disabled.ctx.input(|i| i.pointer.primary_down()));

    let mut enabled = AltDragHarness::new(true, false);
    let mut child_raw = egui::RawInput {
        viewport_id: egui::ViewportId::from_hash_of("child_viewport"),
        events: vec![pointer_btn(
            egui::pos2(450.0, 300.0),
            egui::PointerButton::Primary,
            true,
            Modifiers::ALT,
        )],
        ..Default::default()
    };
    enabled
        .app
        .preprocess_raw_input(&enabled.ctx, &mut child_raw);
    assert_eq!(
        child_raw.events.len(),
        1,
        "non-root viewport events must not be stripped by root Alt+drag"
    );
}

#[test]
fn alt_drag_moves_resizes_suppresses_clicks_and_handles_release_variants() {
    use egui::viewport::ResizeDirection;

    let mut h = AltDragHarness::new(true, false);
    let settings_btn_pos = egui::pos2(870.0, 12.0);
    let move_out = h.run_events(vec![
        egui::Event::PointerMoved(settings_btn_pos),
        pointer_btn(
            settings_btn_pos,
            egui::PointerButton::Primary,
            true,
            Modifiers::ALT,
        ),
    ]);
    assert!(AltDragHarness::root_cmds(&move_out).contains(&egui::ViewportCommand::StartDrag));
    assert!(!h
        .ctx
        .input(|i| i.pointer.primary_down() || i.pointer.primary_pressed()));
    // Releasing mouse button after releasing Alt (Modifiers::NONE) must still be stripped.
    let _ = h.run_events(vec![pointer_btn(
        settings_btn_pos,
        egui::PointerButton::Primary,
        false,
        Modifiers::NONE,
    )]);
    assert!(!h.ctx.input(|i| i.pointer.primary_released()));
    assert!(
        !h.app.settings_dialog.open,
        "Alt+Left over the Settings button must not activate the button"
    );

    // Alt+Right emits BeginResize matching the 3x3 grid cell and sets resize cursor.
    let resize_out = h.run_events(vec![pointer_btn(
        egui::pos2(100.0, 50.0),
        egui::PointerButton::Secondary,
        true,
        Modifiers::ALT,
    )]);
    assert!(AltDragHarness::root_cmds(&resize_out)
        .contains(&egui::ViewportCommand::BeginResize(ResizeDirection::NorthWest)));
    assert_eq!(
        resize_out.platform_output.cursor_icon,
        egui::CursorIcon::ResizeNwSe
    );
    assert!(!h
        .ctx
        .input(|i| i.pointer.secondary_down() || i.pointer.secondary_pressed()));
    let _ = h.run_events(vec![egui::Event::PointerGone]);
    assert!(!h.ctx.input(|i| i.pointer.any_down()));

    // Open in-app modal still allows moving/resizing the top-level window.
    h.app.settings_dialog.open();
    let _ = h.run_events(vec![]);
    let modal_resize = h.run_events(vec![pointer_btn(
        egui::pos2(800.0, 500.0),
        egui::PointerButton::Secondary,
        true,
        Modifiers::ALT,
    )]);
    assert!(AltDragHarness::root_cmds(&modal_resize)
        .contains(&egui::ViewportCommand::BeginResize(ResizeDirection::SouthEast)));
    let _ = h.run_events(vec![egui::Event::PointerGone]);
    h.app.settings_dialog.open = false;

    // Even if neither release nor PointerGone arrives after Alt+Left, a subsequent
    // normal press+release clears stale suppression and delivers cleanly.
    let _ = h.run_events(vec![pointer_btn(
        egui::pos2(450.0, 300.0),
        egui::PointerButton::Primary,
        true,
        Modifiers::ALT,
    )]);
    let _ = h.run_events(vec![pointer_btn(
        egui::pos2(450.0, 300.0),
        egui::PointerButton::Primary,
        true,
        Modifiers::NONE,
    )]);
    assert!(h.ctx.input(|i| i.pointer.primary_down()));
    let _ = h.run_events(vec![pointer_btn(
        egui::pos2(450.0, 300.0),
        egui::PointerButton::Primary,
        false,
        Modifiers::NONE,
    )]);
    assert!(h.ctx.input(|i| i.pointer.primary_released()));
    assert!(!h.ctx.input(|i| i.pointer.any_down()));
}

#[test]
fn alt_drag_respects_modifiers_active_drags_and_intra_frame_cancellations() {
    let mut h = AltDragHarness::new(true, false);

    // Extra modifiers (Ctrl+Alt and Shift+Alt) are not hijacked.
    let ctrl_alt = h.run_events(vec![pointer_btn(
        egui::pos2(450.0, 300.0),
        egui::PointerButton::Primary,
        true,
        Modifiers::ALT.plus(Modifiers::COMMAND),
    )]);
    assert!(!AltDragHarness::root_cmds(&ctrl_alt).contains(&egui::ViewportCommand::StartDrag));
    assert!(h.ctx.input(|i| i.pointer.primary_down()));

    // In-progress non-Alt drag prevents Alt+Right from hijacking.
    let mid_drag = h.run_events(vec![pointer_btn(
        egui::pos2(800.0, 500.0),
        egui::PointerButton::Secondary,
        true,
        Modifiers::ALT,
    )]);
    assert!(!AltDragHarness::root_cmds(&mid_drag)
        .iter()
        .any(|c| matches!(c, egui::ViewportCommand::BeginResize(_))));
    let _ = h.run_events(vec![
        pointer_btn(
            egui::pos2(450.0, 300.0),
            egui::PointerButton::Primary,
            false,
            Modifiers::NONE,
        ),
        pointer_btn(
            egui::pos2(800.0, 500.0),
            egui::PointerButton::Secondary,
            false,
            Modifiers::NONE,
        ),
    ]);

    let shift_alt = h.run_events(vec![pointer_btn(
        egui::pos2(800.0, 500.0),
        egui::PointerButton::Secondary,
        true,
        Modifiers::ALT.plus(Modifiers::SHIFT),
    )]);
    assert!(!AltDragHarness::root_cmds(&shift_alt)
        .iter()
        .any(|c| matches!(c, egui::ViewportCommand::BeginResize(_))));
    let _ = h.run_events(vec![pointer_btn(
        egui::pos2(800.0, 500.0),
        egui::PointerButton::Secondary,
        false,
        Modifiers::NONE,
    )]);

    // Intra-frame Middle press before Alt+Primary blocks hijacking.
    let middle_then_alt = h.run_events(vec![
        pointer_btn(
            egui::pos2(450.0, 300.0),
            egui::PointerButton::Middle,
            true,
            Modifiers::NONE,
        ),
        pointer_btn(
            egui::pos2(450.0, 300.0),
            egui::PointerButton::Primary,
            true,
            Modifiers::ALT,
        ),
    ]);
    assert!(!AltDragHarness::root_cmds(&middle_then_alt)
        .contains(&egui::ViewportCommand::StartDrag));
    let _ = h.run_events(vec![
        pointer_btn(
            egui::pos2(450.0, 300.0),
            egui::PointerButton::Middle,
            false,
            Modifiers::NONE,
        ),
        pointer_btn(
            egui::pos2(450.0, 300.0),
            egui::PointerButton::Primary,
            false,
            Modifiers::NONE,
        ),
    ]);

    // Same-frame press+release suppresses both events without emitting a stale drag.
    let quick_click = h.run_events(vec![
        pointer_btn(
            egui::pos2(450.0, 300.0),
            egui::PointerButton::Primary,
            true,
            Modifiers::ALT,
        ),
        pointer_btn(
            egui::pos2(450.0, 300.0),
            egui::PointerButton::Primary,
            false,
            Modifiers::NONE,
        ),
    ]);
    assert!(!AltDragHarness::root_cmds(&quick_click).contains(&egui::ViewportCommand::StartDrag));
    assert!(!h
        .ctx
        .input(|i| i.pointer.primary_pressed() || i.pointer.primary_released()));

    // Same-frame PointerGone or WindowFocused(false) cancels pending drag.
    let gone_after = h.run_events(vec![
        pointer_btn(
            egui::pos2(450.0, 300.0),
            egui::PointerButton::Primary,
            true,
            Modifiers::ALT,
        ),
        egui::Event::PointerGone,
    ]);
    assert!(!AltDragHarness::root_cmds(&gone_after).contains(&egui::ViewportCommand::StartDrag));

    let blur_after = h.run_events(vec![
        pointer_btn(
            egui::pos2(450.0, 300.0),
            egui::PointerButton::Primary,
            true,
            Modifiers::ALT,
        ),
        egui::Event::WindowFocused(false),
    ]);
    assert!(!AltDragHarness::root_cmds(&blur_after).contains(&egui::ViewportCommand::StartDrag));
    // Trailing release after focus loss must still be stripped.
    let _ = h.run_events(vec![pointer_btn(
        egui::pos2(450.0, 300.0),
        egui::PointerButton::Primary,
        false,
        Modifiers::NONE,
    )]);
    assert!(!h.ctx.input(|i| i.pointer.primary_released()));

    // Pressing Alt+Secondary while Alt+Primary is suppressed must keep Primary suppressed.
    let _ = h.run_events(vec![pointer_btn(
        egui::pos2(450.0, 300.0),
        egui::PointerButton::Primary,
        true,
        Modifiers::ALT,
    )]);
    let _ = h.run_events(vec![pointer_btn(
        egui::pos2(800.0, 500.0),
        egui::PointerButton::Secondary,
        true,
        Modifiers::ALT,
    )]);
    let _ = h.run_events(vec![
        pointer_btn(
            egui::pos2(450.0, 300.0),
            egui::PointerButton::Primary,
            false,
            Modifiers::NONE,
        ),
        pointer_btn(
            egui::pos2(800.0, 500.0),
            egui::PointerButton::Secondary,
            false,
            Modifiers::NONE,
        ),
    ]);
    assert!(!h
        .ctx
        .input(|i| i.pointer.primary_released() || i.pointer.secondary_released()));
}

#[test]
fn alt_drag_respects_viewport_maximized_fullscreen_and_custom_titlebar() {
    // Compositor-reported maximized state allows Alt+Left move, blocks Alt+Right resize
    // while still suppressing the right-click.
    let mut h = AltDragHarness::new(true, false);
    let max_move = h.run_events_with_viewport(
        vec![pointer_btn(
            egui::pos2(450.0, 300.0),
            egui::PointerButton::Primary,
            true,
            Modifiers::ALT,
        )],
        Some(false),
        Some(true),
    );
    assert!(AltDragHarness::root_cmds(&max_move).contains(&egui::ViewportCommand::StartDrag));
    let _ = h.run_events_with_viewport(vec![egui::Event::PointerGone], Some(false), Some(true));

    let max_resize = h.run_events_with_viewport(
        vec![pointer_btn(
            egui::pos2(800.0, 500.0),
            egui::PointerButton::Secondary,
            true,
            Modifiers::ALT,
        )],
        Some(false),
        Some(true),
    );
    assert!(!AltDragHarness::root_cmds(&max_resize)
        .iter()
        .any(|c| matches!(c, egui::ViewportCommand::BeginResize(_))));
    assert!(
        !h.ctx
            .input(|i| i.pointer.secondary_down() || i.pointer.secondary_pressed()),
        "Alt+Right on a maximized window must not leak a context-menu click"
    );
    let _ = h.run_events_with_viewport(vec![egui::Event::PointerGone], Some(false), Some(true));

    // Compositor-reported fullscreen state blocks both Alt+Left move and Alt+Right resize.
    let fs_move = h.run_events_with_viewport(
        vec![pointer_btn(
            egui::pos2(450.0, 300.0),
            egui::PointerButton::Primary,
            true,
            Modifiers::ALT,
        )],
        Some(true),
        Some(false),
    );
    assert!(!AltDragHarness::root_cmds(&fs_move).contains(&egui::ViewportCommand::StartDrag));
    let _ = h.run_events_with_viewport(
        vec![pointer_btn(
            egui::pos2(450.0, 300.0),
            egui::PointerButton::Primary,
            false,
            Modifiers::NONE,
        )],
        Some(true),
        Some(false),
    );
    let fs_resize = h.run_events_with_viewport(
        vec![pointer_btn(
            egui::pos2(800.0, 500.0),
            egui::PointerButton::Secondary,
            true,
            Modifiers::ALT,
        )],
        Some(true),
        Some(false),
    );
    assert!(!AltDragHarness::root_cmds(&fs_resize)
        .iter()
        .any(|c| matches!(c, egui::ViewportCommand::BeginResize(_))));
    let _ = h.run_events_with_viewport(
        vec![pointer_btn(
            egui::pos2(800.0, 500.0),
            egui::PointerButton::Secondary,
            false,
            Modifiers::NONE,
        )],
        Some(true),
        Some(false),
    );

    // With custom_titlebar enabled, Alt+Left over the outer resize border or the Close
    // button emits only StartDrag (no border BeginResize and no Close).
    let mut tb = AltDragHarness::new(true, true);
    let edge_pos = egui::pos2(2.0, 300.0);
    let edge_out = tb.run_events(vec![
        egui::Event::PointerMoved(edge_pos),
        pointer_btn(edge_pos, egui::PointerButton::Primary, true, Modifiers::ALT),
    ]);
    let edge_cmds = AltDragHarness::root_cmds(&edge_out);
    assert!(edge_cmds.contains(&egui::ViewportCommand::StartDrag));
    assert!(!edge_cmds
        .iter()
        .any(|c| matches!(c, egui::ViewportCommand::BeginResize(_))));
    let _ = tb.run_events(vec![egui::Event::PointerGone]);

    let close_pos = egui::pos2(900.0 - TITLEBAR_RESIZE_INSET - TITLEBAR_BUTTON_WIDTH * 0.5, 14.0);
    let close_out = tb.run_events(vec![
        egui::Event::PointerMoved(close_pos),
        pointer_btn(close_pos, egui::PointerButton::Primary, true, Modifiers::ALT),
    ]);
    let close_cmds = AltDragHarness::root_cmds(&close_out);
    assert!(close_cmds.contains(&egui::ViewportCommand::StartDrag));
    assert!(!close_cmds.contains(&egui::ViewportCommand::Close));
}

#[test]
fn alt_drag_recovers_from_stuck_egui_pointer_state_after_grabs_or_focus_loss() {
    use egui::viewport::ResizeDirection;

    // 1. After a custom-titlebar drag grabs the pointer and sends PointerGone without
    // Primary release, egui's PointerState keeps primary_down() == true, yet Alt+Right
    // and Alt+Left must still work on the very first attempt.
    let mut tb = AltDragHarness::new(true, true);
    let titlebar_pos = egui::pos2(300.0, 14.0);
    let _ = tb.run_events(vec![egui::Event::PointerMoved(titlebar_pos)]);
    let _ = tb.run_events(vec![pointer_btn(
        titlebar_pos,
        egui::PointerButton::Primary,
        true,
        Modifiers::NONE,
    )]);
    let titlebar_drag = tb.run_events(vec![egui::Event::PointerMoved(egui::pos2(320.0, 14.0))]);
    assert!(AltDragHarness::root_cmds(&titlebar_drag).contains(&egui::ViewportCommand::StartDrag));
    let _ = tb.run_events(vec![egui::Event::PointerGone]);
    assert!(
        tb.ctx.input(|i| i.pointer.primary_down()),
        "precondition: egui PointerState stays stuck with primary_down after PointerGone"
    );

    let resize_out = tb.run_events(vec![
        egui::Event::PointerMoved(egui::pos2(800.0, 500.0)),
        pointer_btn(
            egui::pos2(800.0, 500.0),
            egui::PointerButton::Secondary,
            true,
            Modifiers::ALT,
        ),
    ]);
    assert!(AltDragHarness::root_cmds(&resize_out)
        .contains(&egui::ViewportCommand::BeginResize(ResizeDirection::SouthEast)));
    let _ = tb.run_events(vec![egui::Event::PointerGone]);

    // 2. After a border-edge BeginResize where the compositor delivers neither release
    // nor PointerGone, Alt+Right must still succeed immediately.
    let edge_pos = egui::pos2(2.0, 300.0);
    let _ = tb.run_events(vec![egui::Event::PointerMoved(edge_pos)]);
    let border_resize = tb.run_events(vec![pointer_btn(
        edge_pos,
        egui::PointerButton::Primary,
        true,
        Modifiers::NONE,
    )]);
    assert!(AltDragHarness::root_cmds(&border_resize)
        .contains(&egui::ViewportCommand::BeginResize(ResizeDirection::West)));
    let alt_resize_after_border = tb.run_events(vec![pointer_btn(
        egui::pos2(100.0, 50.0),
        egui::PointerButton::Secondary,
        true,
        Modifiers::ALT,
    )]);
    assert!(AltDragHarness::root_cmds(&alt_resize_after_border)
        .contains(&egui::ViewportCommand::BeginResize(ResizeDirection::NorthWest)));
    let _ = tb.run_events(vec![egui::Event::PointerGone]);

    // 3. After a normal press interrupted by focus loss (no release delivered),
    // Alt+Right and Alt+Left must work immediately once refocused.
    let mut h = AltDragHarness::new(true, false);
    let _ = h.run_events_with_focus(
        vec![pointer_btn(
            egui::pos2(450.0, 300.0),
            egui::PointerButton::Primary,
            true,
            Modifiers::NONE,
        )],
        true,
        Modifiers::NONE,
    );
    let _ = h.run_events_with_focus(
        vec![egui::Event::WindowFocused(false)],
        false,
        Modifiers::NONE,
    );
    let _ = h.run_events_with_focus(
        vec![egui::Event::WindowFocused(true)],
        true,
        Modifiers::ALT,
    );
    let resize_after_blur = h.run_events_with_focus(
        vec![pointer_btn(
            egui::pos2(800.0, 500.0),
            egui::PointerButton::Secondary,
            true,
            Modifiers::ALT,
        )],
        true,
        Modifiers::ALT,
    );
    assert!(AltDragHarness::root_cmds(&resize_after_blur)
        .contains(&egui::ViewportCommand::BeginResize(ResizeDirection::SouthEast)));
    let _ = h.run_events_with_focus(vec![egui::Event::PointerGone], true, Modifiers::NONE);

    // 4. Even if a prior Primary release was dropped without PointerGone or blur, a
    // fresh Alt+Primary press must not be blocked by the stale Primary down bit.
    let _ = h.run_events(vec![pointer_btn(
        egui::pos2(450.0, 300.0),
        egui::PointerButton::Primary,
        true,
        Modifiers::NONE,
    )]);
    let move_after_dropped_release = h.run_events(vec![pointer_btn(
        egui::pos2(450.0, 300.0),
        egui::PointerButton::Primary,
        true,
        Modifiers::ALT,
    )]);
    assert!(AltDragHarness::root_cmds(&move_after_dropped_release)
        .contains(&egui::ViewportCommand::StartDrag));
}

#[test]
fn alt_drag_starts_from_unfocused_window_same_frame() {
    use egui::viewport::ResizeDirection;

    let mut h = AltDragHarness::new(true, false);
    let settings_btn_pos = egui::pos2(870.0, 12.0);

    // Case A: unfocused Alt+Left delivers PointerButton(NONE) before
    // WindowFocused(true) with RawInput::modifiers == ALT.
    let _ = h.run_events_with_focus(
        vec![egui::Event::WindowFocused(false)],
        false,
        Modifiers::NONE,
    );
    let same_frame_move = h.run_events_with_focus(
        vec![
            egui::Event::PointerMoved(settings_btn_pos),
            pointer_btn(
                settings_btn_pos,
                egui::PointerButton::Primary,
                true,
                Modifiers::NONE,
            ),
            egui::Event::WindowFocused(true),
        ],
        true,
        Modifiers::ALT,
    );
    assert!(AltDragHarness::root_cmds(&same_frame_move).contains(&egui::ViewportCommand::StartDrag));
    let _ = h.run_events_with_focus(
        vec![pointer_btn(
            settings_btn_pos,
            egui::PointerButton::Primary,
            false,
            Modifiers::NONE,
        )],
        true,
        Modifiers::NONE,
    );
    assert!(
        !h.app.settings_dialog.open,
        "unfocused same-frame Alt+Left over Settings must not click the button"
    );

    // Case B: WindowFocused(true) arrives just before PointerButton(NONE)
    // while ModifiersChanged(ALT) updates RawInput::modifiers later in the same frame.
    let _ = h.run_events_with_focus(
        vec![egui::Event::WindowFocused(false)],
        false,
        Modifiers::NONE,
    );
    let same_frame_resize = h.run_events_with_focus(
        vec![
            egui::Event::WindowFocused(true),
            pointer_btn(
                egui::pos2(100.0, 50.0),
                egui::PointerButton::Secondary,
                true,
                Modifiers::NONE,
            ),
        ],
        true,
        Modifiers::ALT,
    );
    assert!(AltDragHarness::root_cmds(&same_frame_resize)
        .contains(&egui::ViewportCommand::BeginResize(ResizeDirection::NorthWest)));
    let _ = h.run_events_with_focus(vec![egui::Event::PointerGone], true, Modifiers::NONE);

    // Negative cases: Ctrl+Alt while unfocused, already-focused press with late Alt,
    // duplicate WindowFocused(true) while already focused, and focused press followed
    // by blur+refocus in the same frame must not hijack.
    let _ = h.run_events_with_focus(
        vec![egui::Event::WindowFocused(false)],
        false,
        Modifiers::NONE,
    );
    let ctrl_alt_unfocused = h.run_events_with_focus(
        vec![
            pointer_btn(
                egui::pos2(450.0, 300.0),
                egui::PointerButton::Primary,
                true,
                Modifiers::NONE,
            ),
            egui::Event::WindowFocused(true),
        ],
        true,
        Modifiers::ALT.plus(Modifiers::COMMAND),
    );
    assert!(!AltDragHarness::root_cmds(&ctrl_alt_unfocused)
        .contains(&egui::ViewportCommand::StartDrag));
    let _ = h.run_events_with_focus(
        vec![pointer_btn(
            egui::pos2(450.0, 300.0),
            egui::PointerButton::Primary,
            false,
            Modifiers::NONE,
        )],
        true,
        Modifiers::NONE,
    );

    let focused_late_alt = h.run_events_with_focus(
        vec![pointer_btn(
            egui::pos2(450.0, 300.0),
            egui::PointerButton::Primary,
            true,
            Modifiers::NONE,
        )],
        true,
        Modifiers::ALT,
    );
    assert!(!AltDragHarness::root_cmds(&focused_late_alt)
        .contains(&egui::ViewportCommand::StartDrag));
    let _ = h.run_events_with_focus(
        vec![pointer_btn(
            egui::pos2(450.0, 300.0),
            egui::PointerButton::Primary,
            false,
            Modifiers::NONE,
        )],
        true,
        Modifiers::NONE,
    );

    let duplicate_focus_event = h.run_events_with_focus(
        vec![
            pointer_btn(
                egui::pos2(450.0, 300.0),
                egui::PointerButton::Primary,
                true,
                Modifiers::NONE,
            ),
            egui::Event::WindowFocused(true),
        ],
        true,
        Modifiers::ALT,
    );
    assert!(!AltDragHarness::root_cmds(&duplicate_focus_event)
        .contains(&egui::ViewportCommand::StartDrag));
    assert!(h.ctx.input(|i| i.pointer.primary_down()));
    let _ = h.run_events_with_focus(
        vec![pointer_btn(
            egui::pos2(450.0, 300.0),
            egui::PointerButton::Primary,
            false,
            Modifiers::NONE,
        )],
        true,
        Modifiers::NONE,
    );

    let focused_press_then_bounce = h.run_events_with_focus(
        vec![
            pointer_btn(
                egui::pos2(450.0, 300.0),
                egui::PointerButton::Primary,
                true,
                Modifiers::NONE,
            ),
            egui::Event::WindowFocused(false),
            egui::Event::WindowFocused(true),
        ],
        true,
        Modifiers::ALT,
    );
    assert!(!AltDragHarness::root_cmds(&focused_press_then_bounce)
        .contains(&egui::ViewportCommand::StartDrag));
    assert!(h.ctx.input(|i| i.pointer.primary_down()));
    let _ = h.run_events_with_focus(
        vec![pointer_btn(
            egui::pos2(450.0, 300.0),
            egui::PointerButton::Primary,
            false,
            Modifiers::NONE,
        )],
        true,
        Modifiers::NONE,
    );
    assert!(
        h.ctx.input(|i| i.pointer.primary_released()),
        "focused non-Alt press before blur+refocus must not leave primary release suppressed"
    );
}

#[test]
fn alt_drag_promotes_two_frame_unfocused_press_and_clears_egui_state() {
    use egui::viewport::ResizeDirection;

    // 1. Two-frame Alt+Left over Settings button suppresses click and leaves
    // egui::PointerState unstuck.
    let mut h = AltDragHarness::new(true, false);
    let settings_btn_pos = egui::pos2(870.0, 12.0);
    let _ = h.run_events_with_focus(
        vec![egui::Event::WindowFocused(false)],
        false,
        Modifiers::NONE,
    );
    let frame1 = h.run_events_with_focus(
        vec![
            egui::Event::PointerMoved(settings_btn_pos),
            pointer_btn(
                settings_btn_pos,
                egui::PointerButton::Primary,
                true,
                Modifiers::NONE,
            ),
        ],
        false,
        Modifiers::NONE,
    );
    assert!(!AltDragHarness::root_cmds(&frame1).contains(&egui::ViewportCommand::StartDrag));
    let frame2 = h.run_events_with_focus(
        vec![egui::Event::WindowFocused(true)],
        true,
        Modifiers::ALT,
    );
    assert!(AltDragHarness::root_cmds(&frame2).contains(&egui::ViewportCommand::StartDrag));
    assert!(!h.ctx.input(|i| i.pointer.any_down()));
    let _ = h.run_events_with_focus(
        vec![pointer_btn(
            settings_btn_pos,
            egui::PointerButton::Primary,
            false,
            Modifiers::NONE,
        )],
        true,
        Modifiers::NONE,
    );
    assert!(!h.app.settings_dialog.open);
    assert!(!h.ctx.input(|i| i.pointer.any_down()));

    // 2. Two-frame Alt+Right resize clears secondary_down and suppresses trailing release.
    let _ = h.run_events_with_focus(
        vec![egui::Event::WindowFocused(false)],
        false,
        Modifiers::NONE,
    );
    let _ = h.run_events_with_focus(
        vec![pointer_btn(
            egui::pos2(800.0, 500.0),
            egui::PointerButton::Secondary,
            true,
            Modifiers::NONE,
        )],
        false,
        Modifiers::NONE,
    );
    let frame2_resize = h.run_events_with_focus(
        vec![egui::Event::WindowFocused(true)],
        true,
        Modifiers::ALT,
    );
    assert!(AltDragHarness::root_cmds(&frame2_resize)
        .contains(&egui::ViewportCommand::BeginResize(ResizeDirection::SouthEast)));
    assert!(!h.ctx.input(|i| i.pointer.secondary_down()));
    let _ = h.run_events_with_focus(
        vec![pointer_btn(
            egui::pos2(800.0, 500.0),
            egui::PointerButton::Secondary,
            false,
            Modifiers::NONE,
        )],
        true,
        Modifiers::NONE,
    );
    assert!(!h.ctx.input(|i| i.pointer.secondary_released()));

    // 3. Two-frame Alt+Right on a maximized window blocks BeginResize without leaving
    // egui::PointerState stuck with secondary_down().
    let _ = h.run_events_with_focus(
        vec![egui::Event::WindowFocused(false)],
        false,
        Modifiers::NONE,
    );
    let mut max_f1 = egui::RawInput {
        events: vec![pointer_btn(
            egui::pos2(800.0, 500.0),
            egui::PointerButton::Secondary,
            true,
            Modifiers::NONE,
        )],
        focused: false,
        ..Default::default()
    };
    {
        let vp = max_f1.viewports.entry(egui::ViewportId::ROOT).or_default();
        vp.focused = Some(false);
        vp.maximized = Some(true);
    }
    let _ = h.run_raw(max_f1);
    let mut max_f2 = egui::RawInput {
        events: vec![egui::Event::WindowFocused(true)],
        focused: true,
        modifiers: Modifiers::ALT,
        ..Default::default()
    };
    {
        let vp = max_f2.viewports.entry(egui::ViewportId::ROOT).or_default();
        vp.focused = Some(true);
        vp.maximized = Some(true);
    }
    let max_f2_out = h.run_raw(max_f2);
    assert!(!AltDragHarness::root_cmds(&max_f2_out)
        .iter()
        .any(|c| matches!(c, egui::ViewportCommand::BeginResize(_))));
    assert!(!h.ctx.input(|i| i.pointer.secondary_down()));

    // 4. Two-frame Alt+Left over a draggable custom-titlebar region cancels the egui
    // drag, while an unfocused press on a resize border that already started BeginResize
    // does not emit a duplicate StartDrag on focus gain.
    let mut tb = AltDragHarness::new(true, true);
    let titlebar_pos = egui::pos2(300.0, 14.0);
    let _ = tb.run_events_with_focus(
        vec![egui::Event::WindowFocused(false)],
        false,
        Modifiers::NONE,
    );
    let _ = tb.run_events_with_focus(
        vec![
            egui::Event::PointerMoved(titlebar_pos),
            pointer_btn(
                titlebar_pos,
                egui::PointerButton::Primary,
                true,
                Modifiers::NONE,
            ),
        ],
        false,
        Modifiers::NONE,
    );
    let tb_focus = tb.run_events_with_focus(
        vec![
            egui::Event::WindowFocused(true),
            egui::Event::PointerMoved(egui::pos2(325.0, 14.0)),
        ],
        true,
        Modifiers::ALT,
    );
    assert!(AltDragHarness::root_cmds(&tb_focus).contains(&egui::ViewportCommand::StartDrag));
    assert!(tb.ctx.dragged_id().is_none());
    assert!(!tb.ctx.input(|i| i.pointer.any_down()));
    let _ = tb.run_events_with_focus(vec![egui::Event::PointerGone], true, Modifiers::NONE);

    let edge_pos = egui::pos2(2.0, 300.0);
    let _ = tb.run_events_with_focus(
        vec![egui::Event::WindowFocused(false)],
        false,
        Modifiers::NONE,
    );
    let border_unfocused = tb.run_events_with_focus(
        vec![
            egui::Event::PointerMoved(edge_pos),
            pointer_btn(
                edge_pos,
                egui::PointerButton::Primary,
                true,
                Modifiers::NONE,
            ),
        ],
        false,
        Modifiers::NONE,
    );
    assert!(AltDragHarness::root_cmds(&border_unfocused)
        .contains(&egui::ViewportCommand::BeginResize(ResizeDirection::West)));
    let border_focus_next = tb.run_events_with_focus(
        vec![egui::Event::WindowFocused(true)],
        true,
        Modifiers::ALT,
    );
    assert!(
        !AltDragHarness::root_cmds(&border_focus_next)
            .contains(&egui::ViewportCommand::StartDrag),
        "border BeginResize already grabbed the drag; focus gain must not emit StartDrag"
    );
}

#[test]
fn alt_drag_two_frame_unfocused_press_cancellations_and_expiration() {
    let mut h = AltDragHarness::new(true, false);

    // Normal click-to-focus (no Alt) does not emit StartDrag.
    let _ = h.run_events_with_focus(
        vec![egui::Event::WindowFocused(false)],
        false,
        Modifiers::NONE,
    );
    let _ = h.run_events_with_focus(
        vec![pointer_btn(
            egui::pos2(450.0, 300.0),
            egui::PointerButton::Primary,
            true,
            Modifiers::NONE,
        )],
        false,
        Modifiers::NONE,
    );
    let normal_focus = h.run_events_with_focus(
        vec![egui::Event::WindowFocused(true)],
        true,
        Modifiers::NONE,
    );
    assert!(!AltDragHarness::root_cmds(&normal_focus).contains(&egui::ViewportCommand::StartDrag));
    let _ = h.run_events_with_focus(
        vec![pointer_btn(
            egui::pos2(450.0, 300.0),
            egui::PointerButton::Primary,
            false,
            Modifiers::NONE,
        )],
        true,
        Modifiers::NONE,
    );

    // Release before WindowFocused(true), release after WindowFocused(true) in the same
    // frame, PointerGone, extra button press, and timeout expiration all cancel promotion.
    let _ = h.run_events_with_focus(
        vec![egui::Event::WindowFocused(false)],
        false,
        Modifiers::NONE,
    );
    let _ = h.run_events_with_focus(
        vec![pointer_btn(
            egui::pos2(450.0, 300.0),
            egui::PointerButton::Primary,
            true,
            Modifiers::NONE,
        )],
        false,
        Modifiers::NONE,
    );
    let released_before_focus = h.run_events_with_focus(
        vec![
            pointer_btn(
                egui::pos2(450.0, 300.0),
                egui::PointerButton::Primary,
                false,
                Modifiers::NONE,
            ),
            egui::Event::WindowFocused(true),
        ],
        true,
        Modifiers::ALT,
    );
    assert!(!AltDragHarness::root_cmds(&released_before_focus)
        .contains(&egui::ViewportCommand::StartDrag));

    let _ = h.run_events_with_focus(
        vec![egui::Event::WindowFocused(false)],
        false,
        Modifiers::NONE,
    );
    let _ = h.run_events_with_focus(
        vec![pointer_btn(
            egui::pos2(450.0, 300.0),
            egui::PointerButton::Primary,
            true,
            Modifiers::NONE,
        )],
        false,
        Modifiers::NONE,
    );
    let released_with_focus = h.run_events_with_focus(
        vec![
            egui::Event::WindowFocused(true),
            pointer_btn(
                egui::pos2(450.0, 300.0),
                egui::PointerButton::Primary,
                false,
                Modifiers::ALT,
            ),
        ],
        true,
        Modifiers::ALT,
    );
    assert!(!AltDragHarness::root_cmds(&released_with_focus)
        .contains(&egui::ViewportCommand::StartDrag));
    assert!(!h.ctx.input(|i| i.pointer.primary_down()));

    let _ = h.run_events_with_focus(
        vec![egui::Event::WindowFocused(false)],
        false,
        Modifiers::NONE,
    );
    let _ = h.run_events_with_focus(
        vec![pointer_btn(
            egui::pos2(450.0, 300.0),
            egui::PointerButton::Primary,
            true,
            Modifiers::NONE,
        )],
        false,
        Modifiers::NONE,
    );
    let gone_before_focus = h.run_events_with_focus(
        vec![egui::Event::PointerGone, egui::Event::WindowFocused(true)],
        true,
        Modifiers::ALT,
    );
    assert!(!AltDragHarness::root_cmds(&gone_before_focus)
        .contains(&egui::ViewportCommand::StartDrag));

    let _ = h.run_events_with_focus(
        vec![egui::Event::WindowFocused(false)],
        false,
        Modifiers::NONE,
    );
    let _ = h.run_events_with_focus(
        vec![pointer_btn(
            egui::pos2(450.0, 300.0),
            egui::PointerButton::Primary,
            true,
            Modifiers::NONE,
        )],
        false,
        Modifiers::NONE,
    );
    let middle_before_focus = h.run_events_with_focus(
        vec![
            pointer_btn(
                egui::pos2(450.0, 300.0),
                egui::PointerButton::Middle,
                true,
                Modifiers::NONE,
            ),
            egui::Event::WindowFocused(true),
        ],
        true,
        Modifiers::ALT,
    );
    assert!(!AltDragHarness::root_cmds(&middle_before_focus)
        .contains(&egui::ViewportCommand::StartDrag));
    let _ = h.run_events_with_focus(vec![egui::Event::PointerGone], true, Modifiers::NONE);

    let _ = h.run_events_with_focus(
        vec![egui::Event::WindowFocused(false)],
        false,
        Modifiers::NONE,
    );
    let _ = h.run_events_with_focus(
        vec![pointer_btn(
            egui::pos2(450.0, 300.0),
            egui::PointerButton::Primary,
            true,
            Modifiers::NONE,
        )],
        false,
        Modifiers::NONE,
    );
    h.sim_time += 1.0;
    let expired_focus = h.run_events_with_focus(
        vec![egui::Event::WindowFocused(true)],
        true,
        Modifiers::ALT,
    );
    assert!(!AltDragHarness::root_cmds(&expired_focus).contains(&egui::ViewportCommand::StartDrag));
}

#[test]
fn ime_preedit_blocks_app_window_and_zoom_shortcuts() {
    let dir = tempfile::tempdir().unwrap();
    let left_path = dir.path().join("left.txt");
    let right_path = dir.path().join("right.txt");

    let ctx = egui::Context::default();
    let mut app = ContraApp::new(
        &ctx,
        LaunchTarget::Files {
            paths: vec![left_path, right_path],
            labels: Vec::new(),
            output: None,
        },
        test_loaded_settings(),
        1.0,
    );
    let run_frame = |ctx: &egui::Context, app: &mut ContraApp, events: Vec<egui::Event>| {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1000.0, 600.0),
            )),
            events,
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| {
            app.update_ui(ctx);
        });
    };
    let key = |k: Key, mods: Modifiers| egui::Event::Key {
        key: k,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: mods,
    };

    for _ in 0..3 {
        run_frame(&ctx, &mut app, vec![]);
    }
    let initial_tabs = app.tabs.len();
    let initial_zoom = app.settings.ui_zoom;

    // Even on the first preedit frame, Ctrl+N (New Tab) and Ctrl+Plus (Zoom In) must yield.
    run_frame(
        &ctx,
        &mut app,
        vec![
            key(Key::N, Modifiers::COMMAND),
            key(Key::Plus, Modifiers::COMMAND),
            egui::Event::Ime(egui::ImeEvent::Preedit("にほん".into())),
        ],
    );
    assert!(app.has_active_ime_preedit());
    assert_eq!(app.tabs.len(), initial_tabs);
    assert_eq!(app.settings.ui_zoom, initial_zoom);

    // Subsequent frames with active preedit continue to suppress window and zoom shortcuts.
    run_frame(
        &ctx,
        &mut app,
        vec![
            key(Key::N, Modifiers::COMMAND),
            key(Key::Equals, Modifiers::COMMAND),
        ],
    );
    assert_eq!(app.tabs.len(), initial_tabs);
    assert_eq!(app.settings.ui_zoom, initial_zoom);

    // Commit ends preedit while still suppressing shortcuts on the commit frame.
    run_frame(
        &ctx,
        &mut app,
        vec![
            egui::Event::Ime(egui::ImeEvent::Commit("日本".into())),
            key(Key::N, Modifiers::COMMAND),
        ],
    );
    assert!(!app.has_active_ime_preedit());
    assert_eq!(app.tabs.len(), initial_tabs);

    // Next frame (no preedit) restores window shortcuts normally.
    run_frame(&ctx, &mut app, vec![key(Key::N, Modifiers::COMMAND)]);
    assert_eq!(app.tabs.len(), initial_tabs + 1);
}

#[test]
fn settings_shortcut_and_tab_switch_close_open_context_menu() {
    let dir = tempfile::tempdir().unwrap();
    let left_dir = dir.path().join("left");
    let right_dir = dir.path().join("right");
    std::fs::create_dir_all(&left_dir).unwrap();
    std::fs::create_dir_all(&right_dir).unwrap();
    std::fs::write(left_dir.join("a.txt"), "left\n").unwrap();
    std::fs::write(right_dir.join("a.txt"), "right\n").unwrap();

    let ctx = egui::Context::default();
    let mut app = ContraApp::new(
        &ctx,
        LaunchTarget::Dirs {
            left: left_dir,
            right: right_dir,
        },
        test_loaded_settings(),
        1.0,
    );
    app.push_launcher_tab();
    app.active = 0;

    let run_frame = |ctx: &egui::Context, app: &mut ContraApp, events: Vec<egui::Event>| {
        let mut raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1000.0, 700.0),
            )),
            events,
            ..Default::default()
        };
        raw.focused = true;
        let _ = ctx.run(raw, |ctx| app.update_ui(ctx));
    };
    let key = |k: Key, mods: Modifiers| egui::Event::Key {
        key: k,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: mods,
    };

    // Wait for directory scan to populate rows.
    for _ in 0..80 {
        run_frame(&ctx, &mut app, vec![]);
        if matches!(&app.tabs[0].kind, Tab::DirDiff(tab) if !tab.is_mutating()) {
            // Press ArrowDown to select row 0 once scan finishes.
            run_frame(&ctx, &mut app, vec![key(Key::ArrowDown, Modifiers::NONE)]);
            if matches!(&app.tabs[0].kind, Tab::DirDiff(tab) if tab.list_selected_for_test().is_some()) {
                break;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }

    // Open row context menu with F10, then open Settings with Ctrl+? -> menu closes cleanly.
    run_frame(&ctx, &mut app, vec![key(Key::F10, Modifiers::NONE)]);
    assert!(matches!(&app.tabs[0].kind, Tab::DirDiff(tab) if tab.is_context_menu_open_for_test()));
    run_frame(
        &ctx,
        &mut app,
        vec![key(Key::Questionmark, Modifiers::COMMAND)],
    );
    assert!(app.settings_dialog.open);
    assert!(matches!(&app.tabs[0].kind, Tab::DirDiff(tab) if !tab.is_context_menu_open_for_test()));

    // Close Settings, re-open menu with F10, switch to tab 1 and back -> menu stays closed.
    app.settings_dialog.open = false;
    run_frame(&ctx, &mut app, vec![]);
    run_frame(&ctx, &mut app, vec![key(Key::F10, Modifiers::NONE)]);
    assert!(matches!(&app.tabs[0].kind, Tab::DirDiff(tab) if tab.is_context_menu_open_for_test()));

    run_frame(
        &ctx,
        &mut app,
        vec![key(Key::PageDown, Modifiers::COMMAND)],
    );
    assert_eq!(app.active, 1);
    run_frame(&ctx, &mut app, vec![key(Key::PageUp, Modifiers::COMMAND)]);
    assert_eq!(app.active, 0);
    assert!(
        matches!(&app.tabs[0].kind, Tab::DirDiff(tab) if !tab.is_context_menu_open_for_test()),
        "switching tabs must close the previous tab's context menu so it does not reopen on return"
    );

    // Ctrl+Tab also closes an open context menu and wraps back to tab 0.
    use eframe::App as _;
    let run_with_hook = |ctx: &egui::Context, app: &mut ContraApp, events: Vec<egui::Event>| {
        let mut raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1000.0, 700.0),
            )),
            events,
            focused: true,
            ..Default::default()
        };
        app.raw_input_hook(ctx, &mut raw);
        let _ = ctx.run(raw, |ctx| app.update_ui(ctx));
    };
    run_frame(&ctx, &mut app, vec![key(Key::F10, Modifiers::NONE)]);
    assert!(matches!(&app.tabs[0].kind, Tab::DirDiff(tab) if tab.is_context_menu_open_for_test()));
    let ctrl = Modifiers::CTRL.plus(Modifiers::COMMAND);
    run_with_hook(&ctx, &mut app, vec![key(Key::Tab, ctrl)]);
    assert_eq!(app.active, 1);
    run_with_hook(&ctx, &mut app, vec![key(Key::Tab, ctrl)]);
    assert_eq!(app.active, 0);
    assert!(
        matches!(&app.tabs[0].kind, Tab::DirDiff(tab) if !tab.is_context_menu_open_for_test()),
        "Ctrl+Tab must close the previous tab's context menu so it does not reopen on return"
    );
}

#[test]
fn ctrl_tab_wraps_tabs_while_page_up_down_clamps_and_rejects_other_modifiers() {
    let ctx = egui::Context::default();
    let mut app = ContraApp::new(&ctx, LaunchTarget::Empty, test_loaded_settings(), 1.0);
    app.push_launcher_tab();
    app.push_launcher_tab();
    assert_eq!(app.tabs.len(), 3);
    assert_eq!(app.active, 2);

    let send = |ctx: &egui::Context, app: &mut ContraApp, modifiers: Modifiers, key: Key| {
        let input = egui::RawInput {
            events: vec![key_press_event(key, modifiers)],
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| {
            app.handle_window_shortcuts(ctx);
        });
    };

    // Ctrl+PageDown clamps at the last tab; Ctrl+PageUp clamps at the first tab.
    send(&ctx, &mut app, Modifiers::COMMAND, Key::PageDown);
    assert_eq!(app.active, 2);
    app.active = 0;
    send(&ctx, &mut app, Modifiers::COMMAND, Key::PageUp);
    assert_eq!(app.active, 0);

    // Ctrl+Tab steps right and wraps from the last tab to the first (both Linux/Win
    // CTRL|COMMAND and macOS-style CTRL-only modifiers).
    let linux_ctrl = Modifiers::CTRL.plus(Modifiers::COMMAND);
    let linux_ctrl_shift = linux_ctrl.plus(Modifiers::SHIFT);
    send(&ctx, &mut app, linux_ctrl, Key::Tab);
    assert_eq!(app.active, 1);
    send(&ctx, &mut app, Modifiers::CTRL, Key::Tab);
    assert_eq!(app.active, 2);
    send(&ctx, &mut app, Modifiers::COMMAND, Key::Tab);
    assert_eq!(app.active, 0);

    // Shift+Ctrl+Tab steps left and wraps from the first tab to the last.
    send(&ctx, &mut app, linux_ctrl_shift, Key::Tab);
    assert_eq!(app.active, 2);
    send(&ctx, &mut app, Modifiers::CTRL.plus(Modifiers::SHIFT), Key::Tab);
    assert_eq!(app.active, 1);
    send(
        &ctx,
        &mut app,
        Modifiers::COMMAND.plus(Modifiers::SHIFT),
        Key::Tab,
    );
    assert_eq!(app.active, 0);

    // Multiple Ctrl+Tab events in one frame accumulate cleanly; opposite steps cancel out;
    // held key-repeats step tabs; key-release events are ignored.
    let send_events = |ctx: &egui::Context, app: &mut ContraApp, events: Vec<egui::Event>| {
        let input = egui::RawInput {
            events,
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| {
            app.handle_window_shortcuts(ctx);
        });
    };
    send_events(
        &ctx,
        &mut app,
        vec![
            key_press_event(Key::Tab, linux_ctrl),
            key_press_event(Key::Tab, linux_ctrl),
        ],
    );
    assert_eq!(app.active, 2);
    send_events(
        &ctx,
        &mut app,
        vec![
            key_press_event(Key::Tab, linux_ctrl),
            key_press_event(Key::Tab, linux_ctrl_shift),
        ],
    );
    assert_eq!(app.active, 2);
    send_events(
        &ctx,
        &mut app,
        vec![egui::Event::Key {
            key: Key::Tab,
            physical_key: None,
            pressed: true,
            repeat: true,
            modifiers: linux_ctrl,
        }],
    );
    assert_eq!(app.active, 0);
    send_events(
        &ctx,
        &mut app,
        vec![egui::Event::Key {
            key: Key::Tab,
            physical_key: None,
            pressed: false,
            repeat: false,
            modifiers: linux_ctrl,
        }],
    );
    assert_eq!(app.active, 0);

    // Unmodified Tab, Shift+Tab, Alt+Tab, Ctrl+Alt+Tab, Shift+Ctrl+Alt+Tab,
    // macOS Cmd+Tab / Shift+Cmd+Tab, and Ctrl+MacCmd+Tab must not switch tabs.
    let mac_cmd = Modifiers::MAC_CMD.plus(Modifiers::COMMAND);
    for ignored in [
        Modifiers::NONE,
        Modifiers::SHIFT,
        Modifiers::ALT,
        Modifiers::ALT.plus(Modifiers::SHIFT),
        linux_ctrl.plus(Modifiers::ALT),
        linux_ctrl_shift.plus(Modifiers::ALT),
        mac_cmd,
        mac_cmd.plus(Modifiers::SHIFT),
        Modifiers::CTRL.plus(Modifiers::MAC_CMD).plus(Modifiers::COMMAND),
    ] {
        send(&ctx, &mut app, ignored, Key::Tab);
        assert_eq!(app.active, 0, "modifiers {ignored:?} should not switch tabs");
    }

    // Single-tab window is a safe no-op for both directions.
    let mut single = ContraApp::new(&ctx, LaunchTarget::Empty, test_loaded_settings(), 1.0);
    send(&ctx, &mut single, linux_ctrl, Key::Tab);
    assert_eq!(single.active, 0);
    send(&ctx, &mut single, linux_ctrl_shift, Key::Tab);
    assert_eq!(single.active, 0);
}

#[test]
fn ctrl_tab_raw_input_hook_avoids_egui_focus_cycling_and_respects_blockers() {
    use eframe::App as _;

    let dir = tempfile::tempdir().unwrap();
    let left_path = dir.path().join("left.txt");
    let right_path = dir.path().join("right.txt");

    let ctx = egui::Context::default();
    let mut app = ContraApp::new(
        &ctx,
        LaunchTarget::Files {
            paths: vec![left_path, right_path],
            labels: Vec::new(),
            output: None,
        },
        test_loaded_settings(),
        1.0,
    );
    app.push_launcher_tab();
    app.push_launcher_tab();
    // Tab 0 = FileDiff (editable), Tab 1 = Launcher, Tab 2 = Launcher.
    app.active = 1;

    let run_eframe = |ctx: &egui::Context, app: &mut ContraApp, events: Vec<egui::Event>| {
        let mut raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1000.0, 700.0),
            )),
            events,
            focused: true,
            ..Default::default()
        };
        app.raw_input_hook(ctx, &mut raw);
        let _ = ctx.run(raw, |ctx| app.update_ui(ctx));
    };

    let ctrl = Modifiers::CTRL.plus(Modifiers::COMMAND);
    let ctrl_shift = ctrl.plus(Modifiers::SHIFT);

    // Initial frames settle with no focused widget on the Launcher tab.
    run_eframe(&ctx, &mut app, vec![]);
    assert_eq!(ctx.memory(|m| m.focused()), None);

    // Ctrl+Tab switches 1 -> 2 without egui Focus::begin_pass focusing a tab-bar button.
    run_eframe(&ctx, &mut app, vec![key_press_event(Key::Tab, ctrl)]);
    assert_eq!(app.active, 2);
    assert_eq!(
        ctx.memory(|m| m.focused()),
        None,
        "Ctrl+Tab must not trigger egui Tab focus cycling onto tab-bar controls"
    );

    // Shift+Ctrl+Tab switches 2 -> 1 without moving focus either.
    run_eframe(&ctx, &mut app, vec![key_press_event(Key::Tab, ctrl_shift)]);
    assert_eq!(app.active, 1);
    assert_eq!(ctx.memory(|m| m.focused()), None);

    // Plain Tab still cycles focus onto the first focusable widget.
    run_eframe(&ctx, &mut app, vec![key_press_event(Key::Tab, Modifiers::NONE)]);
    assert_eq!(app.active, 1);
    assert!(
        ctx.memory(|m| m.focused()).is_some(),
        "plain Tab must still cycle widget focus normally"
    );

    // Switching onto Tab 0 (editable FileDiff) and pressing macOS-style Ctrl+Tab
    // (where `command == false`) steps right to Tab 1 without inserting indentation
    // into the focused editor buffer.
    run_eframe(&ctx, &mut app, vec![key_press_event(Key::Tab, ctrl_shift)]);
    assert_eq!(app.active, 0);
    run_eframe(&ctx, &mut app, vec![]);
    run_eframe(&ctx, &mut app, vec![key_press_event(Key::Tab, Modifiers::CTRL)]);
    assert_eq!(app.active, 1);
    assert!(!app.tabs[0].kind.has_unsaved());

    // While Settings is open, Ctrl+Tab / Shift+Ctrl+Tab switches Settings tabs without
    // changing the main window's active tab or replaying once Settings closes.
    app.settings_dialog.open();
    run_eframe(&ctx, &mut app, vec![]);
    assert_eq!(app.settings_dialog.active_tab(), crate::settings_view::SettingsTab::Ui);
    run_eframe(&ctx, &mut app, vec![key_press_event(Key::Tab, ctrl)]);
    assert_eq!(app.active, 1);
    assert_eq!(app.settings_dialog.active_tab(), crate::settings_view::SettingsTab::Editor);
    run_eframe(&ctx, &mut app, vec![key_press_event(Key::Tab, ctrl_shift)]);
    assert_eq!(app.active, 1);
    assert_eq!(app.settings_dialog.active_tab(), crate::settings_view::SettingsTab::Ui);
    run_eframe(&ctx, &mut app, vec![key_press_event(Key::Tab, ctrl_shift)]);
    assert_eq!(app.active, 1);
    assert_eq!(app.settings_dialog.active_tab(), crate::settings_view::SettingsTab::About);
    app.settings_dialog.close();
    run_eframe(&ctx, &mut app, vec![]);
    assert_eq!(app.active, 1);

    // While a modal dialog is open, Ctrl+Tab is ignored and does not replay after dismissal.
    app.pending_quit = true;
    run_eframe(&ctx, &mut app, vec![key_press_event(Key::Tab, ctrl)]);
    assert_eq!(app.active, 1);
    app.pending_quit = false;
    run_eframe(&ctx, &mut app, vec![]);
    assert_eq!(app.active, 1);

    // While an IME preedit is active, Ctrl+Tab is ignored and does not replay afterwards.
    run_eframe(
        &ctx,
        &mut app,
        vec![
            egui::Event::Ime(egui::ImeEvent::Preedit("nihon".into())),
            key_press_event(Key::Tab, ctrl),
        ],
    );
    assert_eq!(app.active, 1);
    run_eframe(&ctx, &mut app, vec![]);
    assert_eq!(app.active, 1);
}

#[test]
fn tree_background_tabs_stay_deferred_until_first_activation() {
    use eframe::App as _;

    let dir = tempfile::tempdir().unwrap();
    let left_dir = dir.path().join("left");
    let right_dir = dir.path().join("right");
    std::fs::create_dir_all(&left_dir).unwrap();
    std::fs::create_dir_all(&right_dir).unwrap();
    std::fs::write(left_dir.join("a.txt"), "left a\n").unwrap();
    std::fs::write(right_dir.join("a.txt"), "right a\n").unwrap();
    std::fs::write(left_dir.join("b.txt"), "initial left b\n").unwrap();
    std::fs::write(right_dir.join("b.txt"), "initial right b\n").unwrap();
    std::fs::write(left_dir.join("c.txt"), "left c\n").unwrap();
    std::fs::write(right_dir.join("c.txt"), "right c\n").unwrap();

    let ctx = egui::Context::default();
    let mut app = ContraApp::new(
        &ctx,
        LaunchTarget::Dirs {
            left: left_dir.clone(),
            right: right_dir.clone(),
        },
        test_loaded_settings(),
        1.0,
    );

    let run_eframe = |ctx: &egui::Context, app: &mut ContraApp, events: Vec<egui::Event>| {
        let mut raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1000.0, 700.0),
            )),
            events,
            focused: true,
            ..Default::default()
        };
        app.raw_input_hook(ctx, &mut raw);
        let _ = ctx.run(raw, |ctx| app.update_ui(ctx));
    };

    // Wait for directory scan to populate rows.
    for _ in 0..80 {
        run_eframe(&ctx, &mut app, vec![]);
        run_eframe(
            &ctx,
            &mut app,
            vec![key_press_event(Key::A, Modifiers::COMMAND)],
        );
        if matches!(&app.tabs[0].kind, Tab::DirDiff(tab) if tab.list_selected_for_test().is_some())
        {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }

    // Pressing Enter with all 3 files selected opens 3 deferred background tabs while
    // keeping the directory tree tab active.
    let tree_window_title = app.active_window_title().to_owned();
    run_eframe(
        &ctx,
        &mut app,
        vec![key_press_event(Key::Enter, Modifiers::NONE)],
    );
    assert_eq!(app.tabs.len(), 4);
    assert_eq!(app.active, 0);
    assert_eq!(app.active_window_title(), tree_window_title);
    for (idx, tab) in app.tabs.iter().enumerate().skip(1) {
        assert!(
            matches!(tab.kind, Tab::DeferredFileDiff(_)),
            "background tab {idx} must stay deferred before activation"
        );
    }

    // Modify `b.txt` on disk while its background tab is still deferred: activating it
    // later must load the post-edit content, proving the file was never read upfront.
    std::fs::write(right_dir.join("b.txt"), "updated after background open\n").unwrap();

    // Closing an unopened deferred tab removes it directly without materializing it.
    app.request_close_tab(&ctx, 3);
    assert_eq!(app.tabs.len(), 3);
    assert_eq!(app.active, 0);
    assert!(!app.has_modal_open());

    // Ctrl+Tab activates tab 1 (`a.txt`), materializing ONLY tab 1 while tab 2 remains deferred.
    let ctrl = Modifiers::CTRL.plus(Modifiers::COMMAND);
    run_eframe(&ctx, &mut app, vec![key_press_event(Key::Tab, ctrl)]);
    assert_eq!(app.active, 1);
    assert!(matches!(app.tabs[1].kind, Tab::FileDiff(_)));
    assert!(
        matches!(app.tabs[2].kind, Tab::DeferredFileDiff(_)),
        "unactivated tab 2 must remain deferred after activating tab 1"
    );

    // Ctrl+Tab activates tab 2 (`b.txt`), materializing it now and reading the updated disk content.
    run_eframe(&ctx, &mut app, vec![key_press_event(Key::Tab, ctrl)]);
    assert_eq!(app.active, 2);
    assert!(matches!(app.tabs[2].kind, Tab::FileDiff(_)));
    let mut loaded_updated = false;
    for _ in 0..80 {
        run_eframe(&ctx, &mut app, vec![]);
        if let Tab::FileDiff(file_tab) = &app.tabs[2].kind {
            if !file_tab.is_loading() {
                loaded_updated = true;
                break;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(loaded_updated, "activated deferred tab should finish loading");
    // Verify the materialized tab loaded the updated file (not pre-open content).
    if let Tab::FileDiff(file_tab) = &app.tabs[2].kind {
        assert_eq!(file_tab.title(), "b.txt");
        assert_eq!(
            file_tab.pane_text_for_test(1).as_deref(),
            Some("updated after background open\n")
        );
    }

    // Closing the active tree tab when the next tab is deferred materializes the landed-on tab.
    run_eframe(&ctx, &mut app, vec![key_press_event(Key::Tab, ctrl)]);
    assert_eq!(app.active, 0);
    // Open `c.txt` via Shift+Enter (single file background) after selecting it.
    app.open_dir_action_with_activation(
        &ctx,
        DirOpenAction {
            left: Some(left_dir.join("c.txt")),
            right: Some(right_dir.join("c.txt")),
            left_root: None,
            right_root: None,
            rel_path: PathBuf::from("c.txt"),
        },
        false,
    );
    assert_eq!(app.tabs.len(), 4);
    assert_eq!(app.active, 0);
    assert!(matches!(app.tabs[3].kind, Tab::DeferredFileDiff(_)));
    // Close tabs 1 and 2, then close active tab 0 -> active shifts to deferred tab `c.txt` and materializes it.
    app.force_close_tab(&ctx, 2);
    app.force_close_tab(&ctx, 1);
    assert_eq!(app.tabs.len(), 2);
    assert!(matches!(app.tabs[1].kind, Tab::DeferredFileDiff(_)));
    app.force_close_tab(&ctx, 0);
    assert_eq!(app.tabs.len(), 1);
    assert_eq!(app.active, 0);
    assert!(
        matches!(app.tabs[0].kind, Tab::FileDiff(_)),
        "closing active tab onto a deferred tab must materialize the newly active tab"
    );
}

#[test]
fn git_deferred_background_tabs_evaluate_worktree_lazily_and_honor_alt_select_and_settings() {
    use eframe::App as _;

    let dir = tempfile::tempdir().unwrap();
    let repo_root = dir.path().to_path_buf();
    let file_rel = PathBuf::from("lazy.txt");
    let file_abs = repo_root.join(&file_rel);

    let ctx = egui::Context::default();
    let mut app = ContraApp::new(&ctx, LaunchTarget::Empty, test_loaded_settings(), 1.0);

    let run_eframe = |ctx: &egui::Context, app: &mut ContraApp, events: Vec<egui::Event>| {
        let mut raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1000.0, 700.0),
            )),
            events,
            focused: true,
            ..Default::default()
        };
        app.raw_input_hook(ctx, &mut raw);
        let _ = ctx.run(raw, |ctx| app.update_ui(ctx));
    };

    // Open a Git background tab for a file that does NOT exist in the worktree yet.
    let entry = GitEntry {
        repo_root: repo_root.clone(),
        tree_path: file_rel.clone(),
        rel_path: file_rel.clone(),
        orig_path: None,
        status_code: "M".into(),
        similarity: None,
        kind: GitStatusKind::Modified,
        left_present: false,
        right_present: true,
        right_is_symlink: false,
    };
    app.open_git_action_with_activation(
        &ctx,
        GitOpenAction {
            left: GitSide::Tree {
                rev: "HEAD".into(),
                label: "HEAD".into(),
            },
            right: GitSide::Worktree,
            entry,
        },
        false,
    );
    assert_eq!(app.tabs.len(), 2);
    assert_eq!(app.active, 0);
    assert!(matches!(app.tabs[1].kind, Tab::DeferredFileDiff(_)));

    // Create the worktree file AFTER the background tab was opened, and change a
    // FileDiff setting before activating the tab via Alt+2.
    std::fs::write(&file_abs, "created before first activation\n").unwrap();
    app.settings.file_diff.ignore_whitespace = crate::diff_engine::WhitespaceMode::All;

    run_eframe(
        &ctx,
        &mut app,
        vec![key_press_event(Key::Num2, Modifiers::ALT)],
    );
    assert_eq!(app.active, 1);
    assert!(matches!(app.tabs[1].kind, Tab::FileDiff(_)));

    let mut loaded = false;
    for _ in 0..80 {
        run_eframe(&ctx, &mut app, vec![]);
        if let Tab::FileDiff(file_tab) = &app.tabs[1].kind {
            if !file_tab.is_loading() {
                loaded = true;
                break;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(loaded, "materialized Git tab should finish loading");
    if let Tab::FileDiff(file_tab) = &app.tabs[1].kind {
        assert_eq!(
            file_tab.pane_text_for_test(1).as_deref(),
            Some("created before first activation\n"),
            "deferred Git background tab must check worktree existence lazily on activation"
        );
        assert_eq!(
            file_tab.whitespace_mode_for_test(),
            crate::diff_engine::WhitespaceMode::All,
            "deferred tab must pick up settings changed prior to first activation"
        );
    }
}

#[test]
fn repo_top_tab_opens_git_log_foreground_and_deferred_background_tabs() {
    use crate::repo_top::{RepoProjectStatus, RepoScanEvent, RepoScanHandle};
    use eframe::App as _;

    let tmp = tempfile::tempdir().unwrap();
    let repo_top = tmp.path().join("android_ws");
    let proj_dir = repo_top.join("frameworks/base");
    std::fs::create_dir_all(repo_top.join(".repo")).unwrap();
    std::fs::create_dir_all(&proj_dir).unwrap();

    // Verify window title formatting for LaunchTarget::RepoTop.
    let target = LaunchTarget::RepoTop {
        repo_top: repo_top.clone(),
    };
    assert_eq!(
        target.window_title_with_env(None, Some(tmp.path())),
        "contra [~/android_ws]"
    );

    let (tx, rx) = std::sync::mpsc::channel();
    tx.send(RepoScanEvent::ProjectsListed {
        paths: vec![PathBuf::from("frameworks/base")],
    })
    .unwrap();
    tx.send(RepoScanEvent::Batch {
        updates: vec![(
            0,
            RepoProjectStatus {
                rel_path: PathBuf::from("frameworks/base"),
                abs_path: proj_dir.clone(),
                branch: Some("main".into()),
                dirty_files: 1,
                head_not_remote: false,
                local_commits: 0,
                compare_ref: None,
                used_tags_fallback: false,
                error: None,
                scanned: true,
            },
        )],
    })
    .unwrap();
    tx.send(RepoScanEvent::Finished { elapsed_ms: 12.0 }).unwrap();

    let ctx = egui::Context::default();
    let prefetch = StartupPrefetch {
        notifier: crate::RepaintNotifier::new(),
        dpi: crate::dpi::PrefetchedScale::default(),
        fonts: None,
        update_check: crate::self_update::StartupUpdateCheck::Disabled,
        work: PrefetchedTargetWork::RepoTop {
            repo_top: repo_top.clone(),
            handle: RepoScanHandle::from_rx(rx),
        },
    };
    let mut app = ContraApp::new_with_prefetch(
        &ctx,
        target,
        test_loaded_settings(),
        1.0,
        prefetch,
    );

    let run_eframe = |ctx: &egui::Context, app: &mut ContraApp, events: Vec<egui::Event>| {
        let mut raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1000.0, 700.0),
            )),
            events,
            focused: true,
            ..Default::default()
        };
        app.raw_input_hook(ctx, &mut raw);
        let _ = ctx.run(raw, |ctx| app.update_ui(ctx));
    };

    // Initial frame polls scan events and selects `frameworks/base`.
    run_eframe(&ctx, &mut app, vec![]);
    assert_eq!(app.tabs.len(), 1);
    assert!(matches!(app.tabs[0].kind, Tab::RepoTop(_)));
    assert_eq!(app.tabs[0].kind.title(), "repo: android_ws");

    // Shift+Enter opens GitLog in the background (deferred) while staying on RepoTopTab.
    run_eframe(
        &ctx,
        &mut app,
        vec![key_press_event(Key::Enter, Modifiers::SHIFT)],
    );
    assert_eq!(app.tabs.len(), 2);
    assert_eq!(app.active, 0);
    assert!(matches!(app.tabs[0].kind, Tab::RepoTop(_)));
    assert!(matches!(app.tabs[1].kind, Tab::DeferredGitLog(_)));
    assert_eq!(app.tabs[1].kind.title(), "log: frameworks/base");

    // Enter opens GitLog in the foreground in a new tab while keeping RepoTopTab open.
    run_eframe(
        &ctx,
        &mut app,
        vec![key_press_event(Key::Enter, Modifiers::NONE)],
    );
    assert_eq!(app.tabs.len(), 3);
    assert_eq!(app.active, 2);
    assert!(matches!(app.tabs[0].kind, Tab::RepoTop(_)));
    assert!(matches!(app.tabs[1].kind, Tab::DeferredGitLog(_)));
    assert!(matches!(app.tabs[2].kind, Tab::GitLog(_)));
    assert_eq!(app.tabs[2].kind.title(), "log: frameworks/base");

    // Switching to tab 1 via Alt+2 materializes the deferred GitLog tab.
    run_eframe(
        &ctx,
        &mut app,
        vec![key_press_event(Key::Num2, Modifiers::ALT)],
    );
    assert_eq!(app.active, 1);
    match &app.tabs[1].kind {
        Tab::GitLog(log_tab) => {
            assert_eq!(log_tab.repo_root(), proj_dir.as_path());
            assert_eq!(log_tab.title(), "log: frameworks/base");
        }
        _ => panic!("expected DeferredGitLog to materialize into GitLogTab"),
    }
}

#[test]
fn cli_auto_detects_android_repo_when_dir_is_not_a_git_repo() {
    let tmp = tempfile::tempdir().unwrap();
    let android_top = tmp.path().join("android_tree");
    let intermediate = android_top.join("frameworks");
    let git_proj = intermediate.join("base");
    let git_proj_sub = git_proj.join("core");
    std::fs::create_dir_all(android_top.join(".repo")).unwrap();
    std::fs::create_dir_all(&git_proj_sub).unwrap();
    let st = std::process::Command::new("git")
        .env("LC_ALL", "C")
        .arg("-C")
        .arg(&git_proj)
        .args(["init", "-q"])
        .status()
        .unwrap();
    assert!(st.success());

    let canon_top = android_top.canonicalize().unwrap();
    let canon_proj = git_proj.canonicalize().unwrap();

    // 0 args at Android repo root or non-git subdirectory opens RepoTop automatically.
    for cwd in [&android_top, &intermediate] {
        match LaunchTarget::from_cli_with_cwd(vec![], vec![], None, Some(cwd)).unwrap() {
            LaunchTarget::RepoTop { repo_top } => assert_eq!(repo_top, canon_top),
            other => panic!("expected RepoTop for cwd {}, got {other:?}", cwd.display()),
        }
    }

    // 0 args inside a Git project within the Android repo still opens GitLog (not RepoTop).
    for cwd in [&git_proj, &git_proj_sub] {
        match LaunchTarget::from_cli_with_cwd(vec![], vec![], None, Some(cwd)).unwrap() {
            LaunchTarget::GitLog { repo_root, subdir } => {
                assert_eq!(repo_root, canon_proj);
                assert_eq!(subdir, None);
            }
            other => panic!("expected GitLog for cwd {}, got {other:?}", cwd.display()),
        }
    }

    // 1 directory arg for Android repo root or non-git subdir opens RepoTop automatically.
    for dir in [&android_top, &intermediate] {
        match LaunchTarget::from_cli_with_cwd(vec![dir.clone()], vec![], None, None).unwrap() {
            LaunchTarget::RepoTop { repo_top } => assert_eq!(repo_top, canon_top),
            other => panic!("expected RepoTop for dir {}, got {other:?}", dir.display()),
        }
    }

    // 1 directory arg for a Git project (or its subdir) inside the Android repo opens GitLog.
    match LaunchTarget::from_cli_with_cwd(vec![git_proj_sub.clone()], vec![], None, None).unwrap() {
        LaunchTarget::GitLog { repo_root, subdir } => {
            assert_eq!(repo_root, canon_proj);
            assert_eq!(subdir, Some(PathBuf::from("core")));
        }
        other => panic!("expected scoped GitLog for git_proj_sub, got {other:?}"),
    }

    // Inside `.git` metadata of a Git project inside an Android repo falls back to Empty,
    // including through a symlink whose path does not literally contain `.git`.
    assert!(matches!(
        LaunchTarget::from_cli_with_cwd(vec![], vec![], None, Some(&git_proj.join(".git")))
            .unwrap(),
        LaunchTarget::Empty
    ));
    #[cfg(unix)]
    {
        let dot_git_link = tmp.path().join("link_to_git_meta");
        std::os::unix::fs::symlink(git_proj.join(".git"), &dot_git_link).unwrap();
        assert!(matches!(
            LaunchTarget::from_cli_with_cwd(vec![], vec![], None, Some(&dot_git_link)).unwrap(),
            LaunchTarget::Empty
        ));
        assert!(LaunchTarget::from_cli_with_cwd(vec![dot_git_link], vec![], None, None).is_err());
    }

    // Same-directory `.git` + `.repo`: prefers GitLog (target IS a git repo).
    let both_dir = tmp.path().join("both_git_and_repo");
    std::fs::create_dir_all(both_dir.join(".repo")).unwrap();
    let st = std::process::Command::new("git")
        .env("LC_ALL", "C")
        .arg("-C")
        .arg(&both_dir)
        .args(["init", "-q"])
        .status()
        .unwrap();
    assert!(st.success());
    let canon_both = both_dir.canonicalize().unwrap();
    match LaunchTarget::from_cli_with_cwd(vec![both_dir.clone()], vec![], None, None).unwrap() {
        LaunchTarget::GitLog { repo_root, subdir } => {
            assert_eq!(repo_root, canon_both);
            assert_eq!(subdir, None);
        }
        other => panic!("expected GitLog when both .git and .repo live in same dir, got {other:?}"),
    }

    // 3-level nesting: outer `.git` -> middle `.repo` -> inner `.git`.
    // Non-git dirs inside the Android tree pick `.repo`, while the inner Git project picks inner `.git`.
    let outer = tmp.path().join("outer_git");
    let nested_android = outer.join("android");
    let nested_sub = nested_android.join("packages");
    let inner_git = nested_sub.join("app");
    let inner_git_sub = inner_git.join("src");
    std::fs::create_dir_all(nested_android.join(".repo")).unwrap();
    std::fs::create_dir_all(&inner_git_sub).unwrap();
    for g in [&outer, &inner_git] {
        let st = std::process::Command::new("git")
            .env("LC_ALL", "C")
            .arg("-C")
            .arg(g)
            .args(["init", "-q"])
            .status()
            .unwrap();
        assert!(st.success());
    }
    let canon_nested = nested_android.canonicalize().unwrap();
    let canon_inner_git = inner_git.canonicalize().unwrap();
    match LaunchTarget::from_cli_with_cwd(vec![], vec![], None, Some(&nested_sub)).unwrap() {
        LaunchTarget::RepoTop { repo_top } => assert_eq!(repo_top, canon_nested),
        other => panic!("expected closer RepoTop over outer .git, got {other:?}"),
    }
    match LaunchTarget::from_cli_with_cwd(vec![nested_android.clone()], vec![], None, None).unwrap()
    {
        LaunchTarget::RepoTop { repo_top } => assert_eq!(repo_top, canon_nested),
        other => panic!("expected closer RepoTop for 1-arg nested dir, got {other:?}"),
    }
    match LaunchTarget::from_cli_with_cwd(vec![inner_git_sub.clone()], vec![], None, None).unwrap()
    {
        LaunchTarget::GitLog { repo_root, subdir } => {
            assert_eq!(repo_root, canon_inner_git);
            assert_eq!(subdir, Some(PathBuf::from("src")));
        }
        other => panic!("expected inner GitLog over middle .repo and outer .git, got {other:?}"),
    }

    // Launcher `git_or_repo_for_dir` with `scope_git_subdir = false` (empty Repo path)
    // opens unscoped GitLog inside a Git subdir and RepoTop inside an Android repo subdir.
    match LaunchTarget::git_or_repo_for_dir(&git_proj_sub, false).unwrap() {
        LaunchTarget::GitLog { repo_root, subdir } => {
            assert_eq!(repo_root, canon_proj);
            assert_eq!(subdir, None);
        }
        other => panic!("expected unscoped GitLog, got {other:?}"),
    }
    match LaunchTarget::git_or_repo_for_dir(&intermediate, false).unwrap() {
        LaunchTarget::RepoTop { repo_top } => assert_eq!(repo_top, canon_top),
        other => panic!("expected RepoTop, got {other:?}"),
    }
}

#[test]
fn alt_s_toggles_settings_without_leaking_text_and_respects_blockers() {
    use eframe::App as _;

    let dir = tempfile::tempdir().unwrap();
    let left_path = dir.path().join("left.txt");
    let right_path = dir.path().join("right.txt");
    std::fs::write(&left_path, "hello\n").unwrap();
    std::fs::write(&right_path, "world\n").unwrap();

    let ctx = egui::Context::default();
    let mut app = ContraApp::new(
        &ctx,
        LaunchTarget::Files {
            paths: vec![left_path, right_path],
            labels: Vec::new(),
            output: None,
        },
        test_loaded_settings(),
        1.0,
    );

    let run_eframe = |ctx: &egui::Context, app: &mut ContraApp, events: Vec<egui::Event>| {
        let mut raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1000.0, 700.0),
            )),
            events,
            focused: true,
            ..Default::default()
        };
        app.raw_input_hook(ctx, &mut raw);
        let _ = ctx.run(raw, |ctx| app.update_ui(ctx));
    };

    // Settle initial frames so the editable FileDiff pane has focus.
    run_eframe(&ctx, &mut app, vec![]);
    run_eframe(&ctx, &mut app, vec![]);
    assert!(!app.settings_dialog.open);
    assert!(ctx.memory(|m| m.focused()).is_some());

    #[cfg(target_os = "macos")]
    let (settings_key, settings_mods, settings_char) = (Key::Comma, Modifiers::COMMAND, ",");
    #[cfg(not(target_os = "macos"))]
    let (settings_key, settings_mods, settings_char) = (Key::S, Modifiers::ALT, "s");

    // Extra modifiers on the Settings shortcut must not open Settings.
    run_eframe(
        &ctx,
        &mut app,
        vec![key_press_event(settings_key, settings_mods.plus(Modifiers::SHIFT))],
    );
    assert!(!app.settings_dialog.open);
    #[cfg(not(target_os = "macos"))]
    {
        run_eframe(
            &ctx,
            &mut app,
            vec![key_press_event(settings_key, settings_mods.plus(Modifiers::COMMAND))],
        );
        assert!(!app.settings_dialog.open);
    }

    // Settings shortcut (with companion Text as emitted by egui-winit) opens Settings without
    // inserting text into the focused editor pane and surrenders editor focus.
    run_eframe(
        &ctx,
        &mut app,
        vec![
            key_press_event(settings_key, settings_mods),
            egui::Event::Text(settings_char.into()),
        ],
    );
    assert!(app.settings_dialog.open);
    assert!(!app.tabs[0].kind.has_unsaved());
    assert_eq!(ctx.memory(|m| m.focused()), None);

    // Pressing the Settings shortcut again closes Settings and restores focus to the active FileDiff pane.
    run_eframe(
        &ctx,
        &mut app,
        vec![
            key_press_event(settings_key, settings_mods),
            egui::Event::Text(settings_char.into()),
        ],
    );
    assert!(!app.settings_dialog.open);
    assert!(!app.tabs[0].kind.has_unsaved());
    run_eframe(&ctx, &mut app, vec![]);
    assert!(ctx.memory(|m| m.focused()).is_some());

    // Settings shortcut is blocked behind modals and active IME preedit.
    app.pending_quit = true;
    run_eframe(&ctx, &mut app, vec![key_press_event(settings_key, settings_mods)]);
    assert!(!app.settings_dialog.open);
    app.pending_quit = false;

    run_eframe(
        &ctx,
        &mut app,
        vec![
            egui::Event::Ime(egui::ImeEvent::Preedit(settings_char.into())),
            key_press_event(settings_key, settings_mods),
        ],
    );
    assert!(!app.settings_dialog.open);
}

#[test]
fn settings_dialog_traps_tab_and_shift_tab_focus_within_dialog_over_main_window() {
    use eframe::App as _;

    let dir = tempfile::tempdir().unwrap();
    let left_path = dir.path().join("left.txt");
    let right_path = dir.path().join("right.txt");
    std::fs::write(&left_path, "alpha\n").unwrap();
    std::fs::write(&right_path, "beta\n").unwrap();

    let ctx = egui::Context::default();
    let mut app = ContraApp::new(
        &ctx,
        LaunchTarget::Files {
            paths: vec![left_path, right_path],
            labels: Vec::new(),
            output: None,
        },
        test_loaded_settings(),
        1.0,
    )
    .with_custom_titlebar(true);
    app.push_launcher_tab();
    app.active = 1;

    let run_eframe = |ctx: &egui::Context, app: &mut ContraApp, events: Vec<egui::Event>| {
        let mut raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1000.0, 700.0),
            )),
            events,
            focused: true,
            ..Default::default()
        };
        app.raw_input_hook(ctx, &mut raw);
        let _ = ctx.run(raw, |ctx| app.update_ui(ctx));
    };

    run_eframe(&ctx, &mut app, vec![]);
    #[cfg(target_os = "macos")]
    let settings_shortcut = key_press_event(Key::Comma, Modifiers::COMMAND);
    #[cfg(not(target_os = "macos"))]
    let settings_shortcut = key_press_event(Key::S, Modifiers::ALT);
    // Open Settings via platform shortcut.
    run_eframe(&ctx, &mut app, vec![settings_shortcut]);
    assert!(app.settings_dialog.open);

    // Cycle Ctrl+Tab across all 8 Settings tabs and wrap back to Ui without changing app.active.
    let ctrl = Modifiers::CTRL.plus(Modifiers::COMMAND);
    let expected_tabs = [
        crate::settings_view::SettingsTab::Editor,
        crate::settings_view::SettingsTab::FileFilters,
        crate::settings_view::SettingsTab::TextFilters,
        crate::settings_view::SettingsTab::SupportedFiletypes,
        crate::settings_view::SettingsTab::RepoFrequentlyModifiedDirs,
        crate::settings_view::SettingsTab::Shortcuts,
        crate::settings_view::SettingsTab::About,
        crate::settings_view::SettingsTab::Ui,
    ];
    for expected in expected_tabs {
        run_eframe(&ctx, &mut app, vec![key_press_event(Key::Tab, ctrl)]);
        assert_eq!(app.settings_dialog.active_tab(), expected);
        assert_eq!(app.active, 1, "Ctrl+Tab in Settings must not switch main window tabs");
    }

    // Walk forward with Tab across the entire UI tab (including Font size Slider + DragValue)
    // and confirm it wraps cleanly back to the ActiveTab without ever hitting background controls.
    let active_tab_id = ctx.memory(|m| m.focused()).expect("Ctrl+Tab should focus ActiveTab");
    let mut forward_ring = vec![active_tab_id];
    for _ in 0..30 {
        run_eframe(&ctx, &mut app, vec![key_press_event(Key::Tab, Modifiers::NONE)]);
        let id = ctx
            .memory(|m| m.focused())
            .expect("Tab inside Settings must keep focus inside Settings");
        if id == active_tab_id {
            break;
        }
        forward_ring.push(id);
    }
    assert!(
        forward_ring.len() >= 10 && forward_ring.len() < 25,
        "unexpected Settings UI focus ring size: {}",
        forward_ring.len()
    );
    assert_eq!(
        ctx.memory(|m| m.focused()),
        Some(active_tab_id),
        "Tab past Close must wrap directly back to ActiveTab"
    );

    // Walk backward with Shift+Tab from ActiveTab: first Shift+Tab wraps directly to Close,
    // and walking the full ring returns to ActiveTab in reverse order.
    let mut backward_ring = Vec::new();
    for _ in 0..forward_ring.len() {
        run_eframe(
            &ctx,
            &mut app,
            vec![key_press_event(Key::Tab, Modifiers::SHIFT)],
        );
        let id = ctx
            .memory(|m| m.focused())
            .expect("Shift+Tab inside Settings must keep focus inside Settings");
        backward_ring.push(id);
    }
    assert_eq!(
        backward_ring.first().copied(),
        forward_ring.last().copied(),
        "Shift+Tab from ActiveTab must wrap directly to Close"
    );
    assert_eq!(
        backward_ring.last().copied(),
        Some(active_tab_id),
        "Shift+Tab must walk back to ActiveTab without escaping to main window"
    );
    let mut expected_reverse = forward_ring.clone();
    expected_reverse.reverse();
    assert_eq!(
        backward_ring, expected_reverse,
        "Shift+Tab order must be the exact reverse of Tab order"
    );
    // Main window active tab must never have changed during Tab/Shift+Tab cycling.
    assert_eq!(app.active, 1);

    // Cardinal arrow keys and modified Alt+Tab on buttons / sliders inside Settings
    // must never escape focus to the window title-bar 'x' or main-window controls.
    run_eframe(
        &ctx,
        &mut app,
        vec![key_press_event(Key::Tab, Modifiers::SHIFT)],
    );
    let close_id = ctx.memory(|m| m.focused()).unwrap();
    for (mods, key) in [
        (Modifiers::NONE, Key::ArrowLeft),
        (Modifiers::NONE, Key::ArrowRight),
        (Modifiers::NONE, Key::ArrowUp),
        (Modifiers::NONE, Key::ArrowDown),
        (Modifiers::ALT, Key::Tab),
    ] {
        run_eframe(&ctx, &mut app, vec![key_press_event(key, mods)]);
        assert_eq!(
            ctx.memory(|m| m.focused()),
            Some(close_id),
            "key {key:?} ({mods:?}) on Close button must not escape Settings focus"
        );
    }

    // Pressing Space on Close closes Settings and surrenders Close button focus.
    run_eframe(
        &ctx,
        &mut app,
        vec![key_press_event(Key::Space, Modifiers::NONE)],
    );
    assert!(!app.settings_dialog.open);
    assert_eq!(ctx.memory(|m| m.focused()), None);
}

#[test]
fn tab_bar_update_badge_opens_about_and_running_update_blocks_close() {
    use crate::self_update::{InAppUpdateEvent, InAppUpdateResult, UpdateCheckState};
    use crate::settings_view::SettingsTab;

    let ctx = egui::Context::default();
    let mut app = ContraApp::new(
        &ctx,
        LaunchTarget::Empty,
        LoadedSettings {
            settings: Settings::default(),
            load_failed: true,
        },
        1.0,
    );
    app.update_manager
        .set_check_state_for_test(UpdateCheckState::UpdateAvailable {
            current_commit: "aa8ee851234567890abcdef1234567890abcdef1".into(),
            remote_commit: "ff3a86d1234567890abcdef1234567890abcdef1".into(),
            current_dirty: false,
        });

    let _ = ctx.run(
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(1000.0, 700.0),
            )),
            ..Default::default()
        },
        |ctx| {
            app.update_ui(ctx);
        },
    );
    let frame_out = ctx.run(
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(1000.0, 700.0),
            )),
            ..Default::default()
        },
        |ctx| {
            app.update_ui(ctx);
        },
    );

    fn find_text_center(shape: &egui::epaint::Shape, needle: &str) -> Option<egui::Pos2> {
        match shape {
            egui::epaint::Shape::Vec(children) => {
                children.iter().find_map(|c| find_text_center(c, needle))
            }
            egui::epaint::Shape::Text(text) if text.galley.text() == needle => {
                Some(shape.visual_bounding_rect().center())
            }
            _ => None,
        }
    }

    let badge_pos = frame_out
        .shapes
        .iter()
        .find_map(|s| find_text_center(&s.shape, "Update available"))
        .expect("tab bar should display 'Update available' badge");

    let click_events = vec![
        egui::Event::PointerMoved(badge_pos),
        egui::Event::PointerButton {
            pos: badge_pos,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: Modifiers::NONE,
        },
        egui::Event::PointerButton {
            pos: badge_pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: Modifiers::NONE,
        },
    ];
    let _ = ctx.run(
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(1000.0, 700.0),
            )),
            events: click_events,
            ..Default::default()
        },
        |ctx| {
            app.update_ui(ctx);
        },
    );
    assert!(app.settings_dialog.open);
    assert_eq!(app.settings_dialog.active_tab(), SettingsTab::About);

    // Close Settings, start a running update, and verify closing the last tab is blocked.
    app.settings_dialog.close();
    let tx = app.update_manager.start_dummy_update_for_test();
    tx.send(InAppUpdateEvent::OutputLine("Compiling contra".into()))
        .unwrap();
    app.request_close_tab(&ctx, 0);
    assert!(!app.allow_close);
    assert!(app.settings_dialog.open);
    assert_eq!(app.settings_dialog.active_tab(), SettingsTab::About);
    assert!(app.update_manager.close_blocked_warning());

    // Finish the update and verify streaming output + post-install state.
    tx.send(InAppUpdateEvent::Finished(InAppUpdateResult::Succeeded))
        .unwrap();
    app.update_manager.poll(&ctx);
    assert!(!app.update_manager.is_updating());
    assert!(!app.update_manager.close_blocked_warning());
    assert_eq!(
        app.update_manager.tab_bar_badge(),
        Some(crate::self_update::TabBarUpdateBadge::InstalledPendingRestart)
    );
}

/// Drives a `ContraApp` holding several launcher tabs through its tab bar.
struct TabBarHarness {
    ctx: egui::Context,
    app: ContraApp,
    size: egui::Vec2,
    time: f64,
}

impl TabBarHarness {
    fn new(tab_count: usize, position: TabBarPosition) -> Self {
        Self::with_first_tab(LaunchTarget::Empty, tab_count, position)
    }

    fn with_first_tab(target: LaunchTarget, tab_count: usize, position: TabBarPosition) -> Self {
        let ctx = egui::Context::default();
        let mut loaded = test_loaded_settings();
        loaded.settings.tab_bar_position = position;
        let mut app = ContraApp::new(&ctx, target, loaded, 1.0);
        while app.tabs.len() < tab_count {
            app.push_launcher_tab();
        }
        app.active = 0;
        let mut harness = Self {
            ctx,
            app,
            size: egui::vec2(1000.0, 600.0),
            time: 0.0,
        };
        // The second frame lets hit-testing see the widgets laid out by the first.
        harness.frame(vec![]);
        harness.frame(vec![]);
        harness
    }

    fn raw_input(&mut self, events: Vec<egui::Event>) -> egui::RawInput {
        self.time += 0.05;
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, self.size)),
            time: Some(self.time),
            events,
            ..Default::default()
        }
    }

    fn frame(&mut self, events: Vec<egui::Event>) -> egui::FullOutput {
        let input = self.raw_input(events);
        let app = &mut self.app;
        self.ctx.run(input, |ctx| app.update_ui(ctx))
    }

    /// Like `frame`, but also runs the raw input hook as eframe does.
    fn hooked_frame(&mut self, events: Vec<egui::Event>) -> egui::FullOutput {
        use eframe::App as _;
        let mut input = self.raw_input(events);
        self.app.raw_input_hook(&self.ctx, &mut input);
        let app = &mut self.app;
        self.ctx.run(input, |ctx| app.update_ui(ctx))
    }

    /// Runs only the tab bar, so `prefs_dirty` can be observed before the rest of
    /// the frame saves the settings and resets it.
    fn tab_bar_frame(&mut self, events: Vec<egui::Event>) {
        let input = self.raw_input(events);
        let palette = Palette::for_theme(self.app.settings.theme);
        let app = &mut self.app;
        let _ = self.ctx.run(input, |ctx| app.show_tab_bar(ctx, &palette));
    }

    fn button(&mut self, pos: egui::Pos2, button: egui::PointerButton, pressed: bool) {
        self.frame(vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button,
                pressed,
                modifiers: Modifiers::NONE,
            },
        ]);
    }

    fn press(&mut self, pos: egui::Pos2) {
        self.button(pos, egui::PointerButton::Primary, true);
    }

    fn release(&mut self, pos: egui::Pos2) {
        self.button(pos, egui::PointerButton::Primary, false);
    }

    fn move_to(&mut self, pos: egui::Pos2) -> egui::FullOutput {
        self.frame(vec![egui::Event::PointerMoved(pos)])
    }

    fn click(&mut self, pos: egui::Pos2) {
        self.press(pos);
        self.release(pos);
        self.frame(vec![]);
    }

    fn right_click(&mut self, pos: egui::Pos2) -> egui::FullOutput {
        self.button(pos, egui::PointerButton::Secondary, true);
        self.button(pos, egui::PointerButton::Secondary, false);
        // egui sizes a popup invisibly on its first frame.
        self.frame(vec![]);
        self.frame(vec![])
    }

    fn ids(&self) -> Vec<u64> {
        self.app.tabs.iter().map(|t| t.id).collect()
    }

    fn tab_rect(&self, id: u64) -> egui::Rect {
        self.widget_rect(super::tab_bar::tab_item_id(id))
    }

    /// Between frames, `prev_pass` is the frame that was just rendered.
    fn widget_rect(&self, id: egui::Id) -> egui::Rect {
        self.ctx
            .viewport(|v| v.prev_pass.widgets.get(id).map(|w| w.rect))
            .expect("widget should be rendered")
    }

    fn close_button_pos(&self, id: u64) -> egui::Pos2 {
        self.widget_rect(super::tab_bar::tab_item_id(id).with("close"))
            .center()
    }

    /// Drags tab `id` to `to`, leaving the button held there.
    fn drag_and_hold(&mut self, id: u64, to: egui::Pos2) -> egui::FullOutput {
        let from = self.tab_rect(id).left_center() + egui::vec2(12.0, 0.0);
        self.press(from);
        self.move_to(from.lerp(to, 0.5));
        self.move_to(to)
    }
}

#[test]
fn dragging_tabs_reorders_them_in_both_orientations_and_keeps_the_active_tab() {
    for position in [TabBarPosition::Top, TabBarPosition::Left] {
        let mut h = TabBarHarness::new(4, position);
        let ids = h.ids();
        let (a, b, c, d) = (ids[0], ids[1], ids[2], ids[3]);
        let inset = egui::vec2(4.0, 4.0);

        // Drop the active first tab past the middle of the third one.
        let to = h.tab_rect(c).max - inset;
        h.drag_and_hold(a, to);
        assert!(h.app.tab_drag.is_some(), "{position:?}");
        assert_eq!(h.ids(), ids, "order must not change before the drop");
        h.release(to);
        assert_eq!(h.ids(), [b, c, a, d], "{position:?}");
        assert_eq!(h.app.tabs[h.app.active].id, a);
        assert!(h.app.tab_drag.is_none());

        // Drop an inactive tab at the very start; the active tab stays active.
        h.frame(vec![]);
        let to = h.tab_rect(b).min + inset;
        h.drag_and_hold(d, to);
        h.release(to);
        assert_eq!(h.ids(), [d, b, c, a], "{position:?}");
        assert_eq!(h.app.tabs[h.app.active].id, a);

        // Dropping a tab onto itself, or far away from the tab strip, does nothing.
        h.frame(vec![]);
        let itself = h.tab_rect(b).right_center() - egui::vec2(4.0, 0.0);
        h.drag_and_hold(b, itself);
        h.release(itself);
        h.frame(vec![]);
        let far_away = egui::pos2(900.0, 500.0);
        h.drag_and_hold(d, far_away);
        assert!(h.app.tab_drag.is_some());
        h.release(far_away);
        assert_eq!(h.ids(), [d, b, c, a], "{position:?}");
        assert_eq!(h.app.tabs[h.app.active].id, a);
        assert!(!h.app.allow_close);
    }
}

#[test]
fn tab_drag_is_cancelled_by_escape_focus_loss_and_closing_the_tab() {
    let mut h = TabBarHarness::new(3, TabBarPosition::Top);
    let ids = h.ids();
    let to = h.tab_rect(ids[2]).right_center() - egui::vec2(4.0, 0.0);

    h.drag_and_hold(ids[0], to);
    h.frame(vec![key_press_event(Key::Escape, Modifiers::NONE)]);
    assert!(h.app.tab_drag.is_none());
    h.move_to(to - egui::vec2(20.0, 0.0));
    assert!(h.app.tab_drag.is_none(), "a cancelled drag must not resume");
    h.release(to);
    assert_eq!(h.ids(), ids);
    assert_eq!(h.app.active, 0, "releasing a cancelled drag is not a click");

    h.frame(vec![]);
    h.drag_and_hold(ids[0], to);
    assert!(h.app.tab_drag.is_some());
    h.frame(vec![egui::Event::WindowFocused(false)]);
    assert!(h.app.tab_drag.is_none());
    h.release(to);
    assert_eq!(h.ids(), ids);

    // Briefly leaving the window keeps the drag going while the button is held.
    h.frame(vec![]);
    h.drag_and_hold(ids[0], to);
    h.frame(vec![egui::Event::PointerGone]);
    h.frame(vec![]);
    assert!(h.app.tab_drag.is_some());
    h.move_to(to);
    h.frame(vec![key_press_event(Key::Escape, Modifiers::NONE)]);
    h.release(to);
    assert_eq!(h.ids(), ids);

    h.frame(vec![]);
    h.drag_and_hold(ids[0], to);
    h.frame(vec![key_press_event(Key::W, Modifiers::COMMAND)]);
    h.release(to);
    assert_eq!(h.ids(), ids[1..]);
    assert!(h.app.tab_drag.is_none());
}

#[test]
fn tab_clicks_still_select_and_close_and_a_single_tab_cannot_be_dragged() {
    for position in [TabBarPosition::Top, TabBarPosition::Left] {
        let mut h = TabBarHarness::new(3, position);
        let ids = h.ids();
        h.click(h.tab_rect(ids[1]).left_center() + egui::vec2(12.0, 0.0));
        assert_eq!(h.app.active, 1, "{position:?}");

        // egui no longer reports a press held this long as a click.
        let pos = h.tab_rect(ids[2]).left_center() + egui::vec2(12.0, 0.0);
        h.press(pos);
        h.time += 2.0;
        h.move_to(pos + egui::vec2(1.0, 0.0));
        assert!(h.app.tab_drag.is_none());
        h.release(pos);
        assert_eq!(h.app.active, 2, "a long press without movement selects the tab");

        // Dragging from the close button neither moves nor closes the tab.
        h.frame(vec![]);
        let close = h.close_button_pos(ids[0]);
        h.press(close);
        let end = h.tab_rect(ids[2]).center();
        h.move_to(end);
        assert!(h.app.tab_drag.is_none());
        h.release(end);
        assert_eq!(h.ids(), ids);

        h.frame(vec![]);
        h.click(h.close_button_pos(ids[0]));
        assert_eq!(h.ids(), ids[1..]);
        h.click(h.close_button_pos(ids[1]));
        assert_eq!(h.ids(), ids[2..]);

        h.drag_and_hold(ids[2], egui::pos2(500.0, 300.0));
        assert!(h.app.tab_drag.is_none());
        h.release(egui::pos2(500.0, 300.0));
        assert_eq!(h.ids(), ids[2..]);
        assert!(!h.app.allow_close);
    }
}

#[test]
fn tab_context_menu_closes_the_clicked_tab_and_toggles_orientation() {
    let mut h = TabBarHarness::new(3, TabBarPosition::Top);
    let ids = h.ids();

    // The menu acts on the tab under the pointer rather than the active one.
    let out = h.right_click(h.tab_rect(ids[1]).center());
    assert_eq!(h.app.active, 0, "right-clicking must not switch tabs");
    let close = find_label_center(&out.shapes, "Close tab").expect("menu should be open");
    h.click(close);
    assert_eq!(h.ids(), [ids[0], ids[2]]);
    assert_eq!(h.app.active, 0);

    let out = h.right_click(h.tab_rect(ids[2]).center());
    assert!(find_label_center(&out.shapes, "Show tabs horizontally").is_none());
    let vertical = find_label_center(&out.shapes, "Show tabs vertically").unwrap();
    h.click(vertical);
    assert_eq!(h.app.settings.tab_bar_position, TabBarPosition::Left);
    assert_eq!(h.app.active, 0, "using the menu must not switch tabs");
    let (first, second) = (h.tab_rect(ids[0]), h.tab_rect(ids[2]));
    assert_eq!(first.left(), second.left());
    assert!(first.bottom() <= second.top());

    // Right-clicking the close button opens the same menu instead of closing the tab.
    let out = h.right_click(h.close_button_pos(ids[2]));
    let horizontal = find_label_center(&out.shapes, "Show tabs horizontally").unwrap();
    h.click(horizontal);
    assert_eq!(h.app.settings.tab_bar_position, TabBarPosition::Top);
    assert_eq!(h.tab_rect(ids[0]).top(), h.tab_rect(ids[2]).top());

    // Keyboard activation runs the menu item without also clicking the tab behind it.
    h.right_click(h.tab_rect(ids[2]).center());
    h.frame(vec![key_press_event(Key::End, Modifiers::NONE)]);
    h.frame(vec![key_press_event(Key::ArrowUp, Modifiers::NONE)]);
    h.frame(vec![key_press_event(Key::Enter, Modifiers::NONE)]);
    assert_eq!(h.app.settings.tab_bar_position, TabBarPosition::Left);
    assert_eq!(h.app.active, 0);
    let out = h.frame(vec![]);
    assert!(find_label_center(&out.shapes, "Close tab").is_none());
}

#[test]
fn tab_context_menu_opens_settings_via_click_and_keyboard() {
    let mut h = TabBarHarness::new(2, TabBarPosition::Top);
    let ids = h.ids();
    assert!(!h.app.settings_dialog.open);

    // The tab bar button and Settings window title also use the label "Settings";
    // search in reverse paint order and near the open menu's column to target the menu item itself.
    let find_menu_settings = |out: &egui::FullOutput| {
        let close_pos = find_label_center(&out.shapes, "Close tab").expect("menu should be open");
        assert!(
            find_label_center(&out.shapes, SETTINGS_SHORTCUT_LABEL).is_some(),
            "tab context menu Settings item should show its shortcut"
        );
        find_all_label_centers(&out.shapes, "Settings")
            .into_iter()
            .rev()
            .find(|pos| (pos.x - close_pos.x).abs() < 40.0 && pos.y > close_pos.y)
            .expect("tab context menu should include Settings below Close tab")
    };

    // Click the context menu's "Settings" item.
    let out = h.right_click(h.tab_rect(ids[1]).center());
    let menu_settings = find_menu_settings(&out);
    h.click(menu_settings);
    assert!(h.app.settings_dialog.open);
    assert_eq!(h.ids(), ids);
    assert_eq!(h.app.active, 0, "opening Settings must not switch tabs");
    let out = h.frame(vec![]);
    assert!(find_label_center(&out.shapes, "Close tab").is_none());

    // Clicking "Settings" while Settings is already open keeps it open (does not toggle closed).
    let out = h.right_click(h.tab_rect(ids[1]).center());
    let menu_settings = find_menu_settings(&out);
    h.click(menu_settings);
    assert!(h.app.settings_dialog.open);
    assert_eq!(h.ids(), ids);
    assert_eq!(h.app.active, 0);
    let out = h.frame(vec![]);
    assert!(find_label_center(&out.shapes, "Close tab").is_none());

    // Keyboard activation (End -> Enter) also opens Settings without switching tabs.
    h.app.settings_dialog.close();
    h.frame(vec![]);
    assert!(!h.app.settings_dialog.open);
    h.right_click(h.tab_rect(ids[1]).center());
    h.frame(vec![key_press_event(Key::End, Modifiers::NONE)]);
    h.frame(vec![key_press_event(Key::Enter, Modifiers::NONE)]);
    assert!(h.app.settings_dialog.open);
    assert_eq!(h.ids(), ids);
    assert_eq!(h.app.active, 0);
    let out = h.frame(vec![]);
    assert!(find_label_center(&out.shapes, "Close tab").is_none());
}

#[test]
fn vertical_tab_bar_resizes_and_adapts_to_narrow_windows() {
    let mut h = TabBarHarness::new(2, TabBarPosition::Left);
    let initial = h.app.settings.vertical_tab_bar_width;
    let edge = egui::pos2(initial, 300.0);
    h.press(edge);
    h.move_to(edge + egui::vec2(60.0, 0.0));
    h.move_to(edge + egui::vec2(100.0, 0.0));
    let resized = h.app.settings.vertical_tab_bar_width;
    assert!((resized - (initial + 100.0)).abs() <= 2.0, "got {resized}");
    h.release(edge + egui::vec2(100.0, 0.0));
    h.frame(vec![]);
    assert_eq!(h.app.settings.vertical_tab_bar_width, resized);

    // A narrow window shrinks the bar on screen, but the chosen width comes back.
    h.size = egui::vec2(640.0, 400.0);
    h.frame(vec![]);
    h.frame(vec![]);
    let narrow = h.tab_rect(h.app.tabs[0].id).right();
    assert!(narrow <= 256.0, "got {narrow}");
    assert_eq!(h.app.settings.vertical_tab_bar_width, resized);
    h.size = egui::vec2(1000.0, 600.0);
    h.frame(vec![]);
    h.frame(vec![]);
    let wide = h.tab_rect(h.app.tabs[0].id).right();
    assert!(wide > narrow && wide <= resized, "got {wide}");
}

#[test]
fn tab_bar_loading_chrome_reserves_the_same_space_as_the_real_tab_bar() {
    for position in [TabBarPosition::Top, TabBarPosition::Left] {
        let mut h = TabBarHarness::new(2, position);
        h.app.settings.vertical_tab_bar_width = 280.0;
        let palette = Palette::for_theme(h.app.settings.theme);
        let input = || egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1000.0, 600.0),
            )),
            ..Default::default()
        };
        let mut loading = egui::Rect::NOTHING;
        let mut real = egui::Rect::NOTHING;
        let ctx = h.ctx.clone();
        let _ = ctx.run(input(), |ctx| {
            h.app.show_tab_bar_loading_chrome(ctx);
            loading = ctx.available_rect();
        });
        let _ = ctx.run(input(), |ctx| {
            h.app.show_tab_bar(ctx, &palette);
            real = ctx.available_rect();
        });
        assert_eq!(loading, real, "{position:?}");
    }
}

#[test]
fn overflowing_vertical_tabs_keep_the_footer_visible_and_auto_scroll_while_dragging() {
    let mut h = TabBarHarness::new(60, TabBarPosition::Left);
    let ids = h.ids();
    let out = h.frame(vec![]);
    let settings = find_label_center(&out.shapes, "Settings").expect("footer should be visible");
    assert!(settings.y < h.size.y);
    // The close buttons stay clear of the scroll bar at the panel's right edge.
    assert!(h.tab_rect(ids[0]).right() < h.app.settings.vertical_tab_bar_width - 10.0);

    let bottom = egui::pos2(60.0, settings.y);
    h.drag_and_hold(ids[0], bottom);
    let last_top = h.tab_rect(ids[59]).top();
    for _ in 0..200 {
        h.frame(vec![]);
    }
    assert!(h.tab_rect(ids[59]).top() < last_top, "holding near the edge must scroll");
    h.release(bottom);
    assert_eq!(h.ids().last(), Some(&ids[0]), "the tab must reach the end of the list");
    assert_eq!(h.app.tabs[h.app.active].id, ids[0]);

    // Switching to a tab outside the visible part scrolls it into view.
    h.frame(vec![key_press_event(Key::Num1, Modifiers::ALT)]);
    for _ in 0..40 {
        h.frame(vec![]);
    }
    let first = h.tab_rect(ids[1]);
    assert_eq!(h.app.active, 0);
    assert!(first.top() >= 0.0 && first.bottom() < settings.y, "got {first:?}");
}

#[test]
fn overflowing_horizontal_tabs_stay_draggable_and_clickable_below_their_middle() {
    let mut h = TabBarHarness::new(20, TabBarPosition::Top);
    let ids = h.ids();
    let low = |rect: egui::Rect, x: f32| egui::pos2(rect.left() + x, rect.bottom() - 5.0);

    // Hover first, since the scroll bar only widens under the pointer.
    let second = h.tab_rect(ids[1]);
    for _ in 0..10 {
        h.move_to(low(second, 20.0));
    }
    let out = h.right_click(low(second, 20.0));
    assert!(find_label_center(&out.shapes, "Close tab").is_some());
    h.click(low(second, 20.0));
    assert_eq!(h.app.active, 1);

    for _ in 0..20 {
        h.frame(vec![]);
    }
    let from = low(h.tab_rect(ids[1]), 12.0);
    let to = low(h.tab_rect(ids[2]), h.tab_rect(ids[2]).width() - 4.0);
    h.press(from);
    h.move_to(from.lerp(to, 0.5));
    h.move_to(to);
    h.release(to);
    assert_eq!(h.ids()[..3], [ids[0], ids[2], ids[1]]);
}

#[test]
fn settings_checkbox_switches_the_tab_bar_orientation() {
    let mut h = TabBarHarness::new(2, TabBarPosition::Top);
    let ids = h.ids();
    h.app.settings_dialog.open();
    h.frame(vec![]);
    h.frame(vec![]);
    for expected in [TabBarPosition::Left, TabBarPosition::Top] {
        let out = h.frame(vec![]);
        let checkbox = find_label_center(&out.shapes, "Show tabs vertically")
            .expect("the UI settings should offer vertical tabs");
        h.click(checkbox);
        assert_eq!(h.app.settings.tab_bar_position, expected);
        let stacked = h.tab_rect(ids[0]).bottom() <= h.tab_rect(ids[1]).top();
        assert_eq!(stacked, expected == TabBarPosition::Left);
    }
}

#[test]
fn open_tab_menu_or_tab_drag_blocks_shortcuts_of_the_active_tab() {
    let dir = tempfile::tempdir().unwrap();
    let (left, right) = (dir.path().join("left"), dir.path().join("right"));
    std::fs::create_dir_all(&left).unwrap();
    std::fs::create_dir_all(&right).unwrap();
    std::fs::write(left.join("a.txt"), "left\n").unwrap();
    std::fs::write(right.join("a.txt"), "right\n").unwrap();
    let mut h = TabBarHarness::with_first_tab(
        LaunchTarget::Dirs { left, right },
        2,
        TabBarPosition::Top,
    );
    let ids = h.ids();
    for _ in 0..200 {
        h.frame(vec![key_press_event(Key::ArrowDown, Modifiers::NONE)]);
        if matches!(&h.app.tabs[0].kind, Tab::DirDiff(t) if t.list_selected_for_test().is_some()) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(!h.app.has_modal_open());
    let delete = || vec![key_press_event(Key::Delete, Modifiers::NONE)];

    let out = h.right_click(h.tab_rect(ids[1]).center());
    assert!(find_label_center(&out.shapes, "Close tab").is_some());
    h.frame(delete());
    assert!(!h.app.has_modal_open(), "Delete must not reach the tab behind the menu");
    h.frame(vec![key_press_event(Key::Escape, Modifiers::NONE)]);

    let to = h.tab_rect(ids[1]).right_center() - egui::vec2(4.0, 0.0);
    h.drag_and_hold(ids[0], to);
    assert!(h.app.tab_drag.is_some());
    h.frame(delete());
    assert!(!h.app.has_modal_open(), "Delete must not act on the tab during a drag");
    h.frame(vec![key_press_event(Key::Escape, Modifiers::NONE)]);
    h.release(to);

    // The shortcut works again once neither is active.
    h.frame(vec![]);
    h.frame(delete());
    assert!(h.app.has_modal_open());
}

#[test]
fn tab_menu_keyboard_navigation_works_while_settings_is_open() {
    let mut h = TabBarHarness::new(2, TabBarPosition::Top);
    let ids = h.ids();
    h.app.settings_dialog.open();
    h.hooked_frame(vec![]);
    h.hooked_frame(vec![]);
    h.right_click(h.tab_rect(ids[1]).center());
    // Step through the first 3 menu items ("Detach to new window", "Close tab",
    // "Show tabs vertically") to land on "Show tabs vertically".
    for _ in 0..3 {
        h.hooked_frame(vec![key_press_event(Key::Tab, Modifiers::NONE)]);
    }
    h.hooked_frame(vec![key_press_event(Key::Enter, Modifiers::NONE)]);
    assert_eq!(h.ids(), ids);
    assert_eq!(h.app.settings.tab_bar_position, TabBarPosition::Left);
    assert!(h.app.settings_dialog.open);
}

#[test]
fn vertical_tab_bar_cannot_be_resized_behind_a_modal() {
    let mut h = TabBarHarness::new(2, TabBarPosition::Left);
    let width = h.app.settings.vertical_tab_bar_width;
    h.app.pending_close_id = Some(h.app.tabs[0].id);
    h.frame(vec![]);
    h.frame(vec![]);
    let edge = egui::pos2(width, 550.0);
    h.press(edge);
    h.move_to(edge + egui::vec2(40.0, 0.0));
    h.move_to(edge + egui::vec2(80.0, 0.0));
    h.release(edge + egui::vec2(80.0, 0.0));
    assert!(h.app.has_modal_open());
    assert_eq!(h.app.settings.vertical_tab_bar_width, width);
}

#[test]
fn vertical_tab_bar_width_is_saved_once_per_resize_even_if_interrupted() {
    let press_at = |pos| {
        vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: Modifiers::NONE,
            },
        ]
    };
    let mut h = TabBarHarness::new(2, TabBarPosition::Left);
    let edge = egui::pos2(h.app.settings.vertical_tab_bar_width, 300.0);
    h.tab_bar_frame(vec![]);
    h.app.prefs_dirty = false;

    // Pressing the divider without moving it changes nothing worth saving.
    h.tab_bar_frame(press_at(edge));
    h.tab_bar_frame(vec![]);
    h.ctx.stop_dragging();
    h.tab_bar_frame(vec![egui::Event::PointerButton {
        pos: edge,
        button: egui::PointerButton::Primary,
        pressed: false,
        modifiers: Modifiers::NONE,
    }]);
    h.tab_bar_frame(vec![]);
    assert!(!h.app.prefs_dirty);

    h.tab_bar_frame(press_at(edge));
    h.tab_bar_frame(vec![egui::Event::PointerMoved(edge + egui::vec2(50.0, 0.0))]);
    h.tab_bar_frame(vec![egui::Event::PointerMoved(edge + egui::vec2(60.0, 0.0))]);
    assert!(h.app.settings.vertical_tab_bar_width > edge.x + 40.0);
    assert!(!h.app.prefs_dirty, "must not save on every frame of the drag");
    // An Alt+drag window move ends the drag this way, without a normal release.
    h.ctx.stop_dragging();
    h.tab_bar_frame(vec![]);
    assert!(h.app.prefs_dirty);
    h.app.prefs_dirty = false;
    h.tab_bar_frame(vec![]);
    assert!(!h.app.prefs_dirty);
}

#[test]
fn tabs_do_not_auto_scroll_while_dragged_away_from_the_tab_bar() {
    let mut h = TabBarHarness::new(60, TabBarPosition::Left);
    let ids = h.ids();
    h.drag_and_hold(ids[0], egui::pos2(700.0, 590.0));
    let before = h.tab_rect(ids[59]).top();
    for _ in 0..20 {
        h.frame(vec![]);
    }
    assert!(h.app.tab_drag.is_some());
    assert_eq!(h.tab_rect(ids[59]).top(), before);
}

#[test]
fn tab_drag_ends_when_only_one_tab_remains_or_settings_opens() {
    let mut h = TabBarHarness::new(2, TabBarPosition::Top);
    let ids = h.ids();
    let away = egui::pos2(600.0, 14.0);
    h.drag_and_hold(ids[1], away);
    assert!(h.app.tab_drag.is_some());
    h.frame(vec![key_press_event(Key::W, Modifiers::COMMAND)]);
    assert_eq!(h.ids(), ids[1..]);
    assert!(h.app.tab_drag.is_none());

    let mut h = TabBarHarness::new(2, TabBarPosition::Top);
    h.drag_and_hold(h.app.tabs[1].id, away);
    assert!(h.app.tab_drag.is_some());
    h.app.settings_dialog.open();
    h.frame(vec![]);
    assert!(h.app.tab_drag.is_none());
}

#[test]
fn escape_reaches_a_modal_that_interrupts_a_tab_drag() {
    let mut h = TabBarHarness::new(2, TabBarPosition::Top);
    h.drag_and_hold(h.app.tabs[1].id, egui::pos2(600.0, 14.0));
    assert!(h.app.tab_drag.is_some());
    h.app.pending_close_id = Some(h.app.tabs[0].id);
    h.frame(vec![key_press_event(Key::Escape, Modifiers::NONE)]);
    assert!(h.app.tab_drag.is_none());
    assert!(!h.app.has_modal_open(), "Escape must dismiss the modal");
}

#[test]
fn tab_menu_does_not_open_during_a_tab_drag() {
    let mut h = TabBarHarness::new(3, TabBarPosition::Top);
    let ids = h.ids();
    let over = h.tab_rect(ids[1]).center();
    h.drag_and_hold(ids[0], over);
    assert!(h.app.tab_drag.is_some());
    let out = h.right_click(over);
    assert!(find_label_center(&out.shapes, "Close tab").is_none());
    h.release(over);
    assert_eq!(h.ids(), ids);
}

#[test]
fn long_press_released_away_from_the_tab_does_not_select_it() {
    let mut h = TabBarHarness::new(3, TabBarPosition::Top);
    let ids = h.ids();
    let pos = h.tab_rect(ids[2]).center();
    h.press(pos);
    h.time += 2.0;
    h.frame(vec![]);
    // The pointer moves and releases within a single frame.
    h.release(egui::pos2(600.0, 400.0));
    assert_eq!(h.app.active, 0);
    assert_eq!(h.ids(), ids);
}

#[test]
fn open_tab_menu_blocks_editing_shortcuts_of_the_active_file_diff() {
    let dir = tempfile::tempdir().unwrap();
    let paths = vec![dir.path().join("a.txt"), dir.path().join("b.txt")];
    // Both sides have text in the chunk at the caret, so whichever pane is focused
    // has something to delete.
    std::fs::write(&paths[0], "left\nsame\nend\n").unwrap();
    std::fs::write(&paths[1], "right\nsame\nend\n").unwrap();
    let target = LaunchTarget::Files { paths, labels: Vec::new(), output: None };
    let mut h = TabBarHarness::with_first_tab(target, 2, TabBarPosition::Top);
    let ids = h.ids();
    for _ in 0..40 {
        h.frame(vec![]);
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let delete_chunk = || vec![key_press_event(Key::Delete, Modifiers::ALT)];

    let out = h.right_click(h.tab_rect(ids[1]).center());
    assert!(find_label_center(&out.shapes, "Close tab").is_some());
    h.frame(delete_chunk());
    assert!(!h.app.tabs[0].kind.has_unsaved(), "the menu must block chunk deletion");

    h.frame(vec![key_press_event(Key::Escape, Modifiers::NONE)]);
    h.frame(vec![]);
    h.frame(delete_chunk());
    assert!(h.app.tabs[0].kind.has_unsaved(), "the shortcut must work without the menu");
}

#[derive(Default)]
struct MockViewportState {
    pending_events: std::collections::HashMap<egui::ViewportId, Vec<egui::Event>>,
    pending_close: std::collections::HashSet<egui::ViewportId>,
    builders: std::collections::HashMap<egui::ViewportId, egui::ViewportBuilder>,
    outputs: std::collections::HashMap<egui::ViewportId, egui::FullOutput>,
    time: f64,
}

/// Installs an immediate-viewport renderer that runs each child viewport in its
/// own `egui::Context::run` pass, mirroring `eframe`'s `render_immediate_viewport`.
struct ImmediateViewportHarness {
    ctx: egui::Context,
    app: ContraApp,
    size: egui::Vec2,
    time: f64,
    state: std::rc::Rc<std::cell::RefCell<MockViewportState>>,
}

impl ImmediateViewportHarness {
    fn new(target: LaunchTarget, tab_count: usize, custom_titlebar: bool) -> Self {
        let ctx = egui::Context::default();
        ctx.set_embed_viewports(false);
        let state = std::rc::Rc::new(std::cell::RefCell::new(MockViewportState::default()));
        let state_cb = std::rc::Rc::downgrade(&state);
        egui::Context::set_immediate_viewport_renderer(move |egui_ctx, immediate| {
            let Some(state_rc) = state_cb.upgrade() else {
                return;
            };
            let vp_id = immediate.ids.this;
            let (events, close_requested, time) = {
                let mut s = state_rc.borrow_mut();
                s.builders.insert(vp_id, immediate.builder.clone());
                let events = s.pending_events.remove(&vp_id).unwrap_or_default();
                let close = s.pending_close.remove(&vp_id);
                (events, close, s.time)
            };
            let mut vp_info = egui::ViewportInfo {
                focused: Some(true),
                ..Default::default()
            };
            if close_requested {
                vp_info.events.push(egui::ViewportEvent::Close);
            }
            let mut viewports = egui::ViewportIdMap::default();
            viewports.insert(vp_id, vp_info);
            let child_input = egui::RawInput {
                viewport_id: vp_id,
                viewports,
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(900.0, 600.0),
                )),
                time: Some(time),
                events,
                ..Default::default()
            };
            let mut cb = immediate.viewport_ui_cb;
            let out = egui_ctx.run(child_input, |vp_ctx| cb(vp_ctx));
            state_rc.borrow_mut().outputs.insert(vp_id, out);
        });

        let mut app = ContraApp::new(&ctx, target, test_loaded_settings(), 1.0)
            .with_custom_titlebar(custom_titlebar);
        while app.tabs.len() < tab_count {
            app.push_launcher_tab();
        }
        app.active = 0;
        let mut h = Self {
            ctx,
            app,
            size: egui::vec2(1000.0, 600.0),
            time: 0.0,
            state,
        };
        h.frame(vec![]);
        h.frame(vec![]);
        h
    }

    fn frame(&mut self, root_events: Vec<egui::Event>) -> egui::FullOutput {
        self.frame_with_root_close(root_events, false)
    }

    fn frame_with_root_close(
        &mut self,
        root_events: Vec<egui::Event>,
        root_close_requested: bool,
    ) -> egui::FullOutput {
        self.time += 0.05;
        self.state.borrow_mut().time = self.time;
        let mut vp_info = egui::ViewportInfo {
            focused: Some(true),
            ..Default::default()
        };
        if root_close_requested {
            vp_info.events.push(egui::ViewportEvent::Close);
        }
        let mut viewports = egui::ViewportIdMap::default();
        viewports.insert(egui::ViewportId::ROOT, vp_info);
        let input = egui::RawInput {
            viewport_id: egui::ViewportId::ROOT,
            viewports,
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, self.size)),
            time: Some(self.time),
            events: root_events,
            ..Default::default()
        };
        let app = &mut self.app;
        self.ctx.run(input, |ctx| app.update_ui(ctx))
    }

    fn queue_child_events(&self, vp_id: egui::ViewportId, events: Vec<egui::Event>) {
        self.state
            .borrow_mut()
            .pending_events
            .entry(vp_id)
            .or_default()
            .extend(events);
    }

    fn click_in_child(&mut self, vp_id: egui::ViewportId, pos: egui::Pos2) {
        self.queue_child_events(
            vp_id,
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: Modifiers::NONE,
                },
            ],
        );
        self.frame(vec![]);
        self.queue_child_events(
            vp_id,
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: Modifiers::NONE,
                },
            ],
        );
        self.frame(vec![]);
    }

    fn child_label_center(&self, vp_id: egui::ViewportId, text: &str) -> Option<egui::Pos2> {
        self.state
            .borrow()
            .outputs
            .get(&vp_id)
            .and_then(|out| find_label_center(&out.shapes, text))
    }

    fn child_builder(&self, vp_id: egui::ViewportId) -> Option<egui::ViewportBuilder> {
        self.state.borrow().builders.get(&vp_id).cloned()
    }

    fn wait_for_file_diff_loaded(&mut self, tab_idx: usize) {
        let mut loaded = false;
        for _ in 0..200 {
            self.frame(vec![]);
            if matches!(
                self.app.tabs.get(tab_idx).map(|e| &e.kind),
                Some(Tab::FileDiff(tab)) if !tab.is_loading()
            ) {
                loaded = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(loaded, "file diff tab should finish loading");
        // Run one extra frame so the loaded editable pane acquires focus.
        self.frame(vec![]);
    }
}

#[test]
fn detached_viewport_sizes_accounts_for_zoom_factor() {
    let (size, min) = super::detached::detached_viewport_sizes([1200.0, 800.0], 2.0);
    assert_eq!(size, [600.0, 400.0]);
    assert_eq!(min, [MIN_WINDOW_SIZE[0] / 2.0, MIN_WINDOW_SIZE[1] / 2.0]);

    // Window sizes smaller than MIN_WINDOW_SIZE clamp to the scaled minimum.
    let (clamped, min_clamped) = super::detached::detached_viewport_sizes([100.0, 100.0], 1.5);
    assert_eq!(clamped, min_clamped);

    // Invalid zoom factors fall back to 1.0.
    for invalid in [0.0, -1.0, f32::NAN, f32::INFINITY] {
        let (s, m) = super::detached::detached_viewport_sizes([1000.0, 700.0], invalid);
        assert_eq!(s, [1000.0, 700.0]);
        assert_eq!(m, MIN_WINDOW_SIZE);
    }
}

#[test]
fn tab_context_menu_detaches_tab_and_disables_detach_when_only_one_tab_remains() {
    // With only one tab in the main window, "Detach to new window" is shown disabled.
    let mut single = TabBarHarness::new(1, TabBarPosition::Top);
    let single_ids = single.ids();
    let out = single.right_click(single.tab_rect(single_ids[0]).center());
    let detach_pos = find_label_center(&out.shapes, "Detach to new window")
        .expect("disabled Detach item should appear in menu");
    single.click(detach_pos);
    assert_eq!(single.ids(), single_ids, "single remaining main tab must not detach");
    assert!(single.app.detached.is_empty());

    // With two tabs, "Detach to new window" moves the clicked tab into a detached window.
    let mut h = TabBarHarness::new(2, TabBarPosition::Top);
    let ids = h.ids();
    let out = h.right_click(h.tab_rect(ids[1]).center());
    let detach_pos = find_label_center(&out.shapes, "Detach to new window")
        .expect("context menu should offer Detach to new window");
    h.click(detach_pos);

    assert_eq!(h.ids(), [ids[0]]);
    assert_eq!(h.app.detached.len(), 1);
    assert_eq!(h.app.detached[0].entry.id, ids[1]);
    assert_eq!(h.app.active, 0);
}

#[test]
fn detaching_deferred_background_tab_materializes_it_immediately() {
    let dir = tempfile::tempdir().unwrap();
    let left_dir = dir.path().join("left");
    let right_dir = dir.path().join("right");
    std::fs::create_dir_all(&left_dir).unwrap();
    std::fs::create_dir_all(&right_dir).unwrap();
    let left_file = left_dir.join("a.txt");
    let right_file = right_dir.join("a.txt");
    std::fs::write(&left_file, "alpha\n").unwrap();
    std::fs::write(&right_file, "beta\n").unwrap();

    let ctx = egui::Context::default();
    let mut app = ContraApp::new(&ctx, LaunchTarget::Empty, test_loaded_settings(), 1.0);
    app.open_dir_action_with_activation(
        &ctx,
        DirOpenAction {
            rel_path: std::path::PathBuf::from("a.txt"),
            left: Some(left_file),
            right: Some(right_file),
            left_root: Some(left_dir),
            right_root: Some(right_dir),
        },
        false,
    );
    assert_eq!(app.tabs.len(), 2);
    assert!(matches!(app.tabs[1].kind, Tab::DeferredFileDiff(_)));

    app.detach_tab(&ctx, 1);
    assert_eq!(app.tabs.len(), 1);
    assert_eq!(app.detached.len(), 1);
    assert!(
        matches!(app.detached[0].entry.kind, Tab::FileDiff(_)),
        "detached deferred tab must be materialized immediately"
    );
}

#[test]
fn detached_immediate_window_renders_slim_top_bar_and_reattaches_on_button_and_close() {
    for custom_titlebar in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.txt");
        let b = dir.path().join("b.txt");
        std::fs::write(&a, "left\n").unwrap();
        std::fs::write(&b, "right\n").unwrap();
        let target = LaunchTarget::Files {
            paths: vec![a, b],
            labels: Vec::new(),
            output: None,
        };
        let mut h = ImmediateViewportHarness::new(target, 2, custom_titlebar);
        h.wait_for_file_diff_loaded(0);
        h.frame(vec![egui::Event::Text("edited ".into())]);
        assert!(h.app.tabs[0].kind.has_unsaved());
        let file_tab_id = h.app.tabs[0].id;
        h.app.detach_tab(&h.ctx, 0);
        assert_eq!(h.app.tabs.len(), 1);
        assert_eq!(h.app.detached.len(), 1);
        let vp_id = h.app.detached[0].viewport_id;
        h.frame(vec![]);
        h.frame(vec![]);

        let builder = h
            .child_builder(vp_id)
            .expect("detached viewport should render via immediate callback");
        assert_eq!(builder.decorations, Some(!custom_titlebar));

        // 1. Move back via the slim top bar button (present in both chrome modes).
        let move_btn = h
            .child_label_center(vp_id, "Move to main window")
            .expect("slim top bar must show Move to main window button");
        h.click_in_child(vp_id, move_btn);
        assert!(h.app.detached.is_empty());
        assert_eq!(h.app.tabs.len(), 2);
        assert_eq!(h.app.tabs[h.app.active].id, file_tab_id);
        assert!(h.app.tabs[h.app.active].kind.has_unsaved());

        // 2. Detach again and close via OS window Close (ViewportEvent::Close):
        // must re-attach intact without prompting or losing edits.
        let idx = h.app.active;
        h.app.detach_tab(&h.ctx, idx);
        let vp_id2 = h.app.detached[0].viewport_id;
        assert_ne!(vp_id2, vp_id, "each detach should allocate a fresh ViewportId");
        h.frame(vec![]);
        h.state.borrow_mut().pending_close.insert(vp_id2);
        h.frame(vec![]);
        assert!(h.app.detached.is_empty(), "OS close must re-attach detached tab");
        assert_eq!(h.app.tabs.len(), 2);
        assert_eq!(h.app.tabs[h.app.active].id, file_tab_id);
        assert!(h.app.tabs[h.app.active].kind.has_unsaved());

        // 3. When custom titlebar is active, clicking its Close button also re-attaches.
        if custom_titlebar {
            let idx = h.app.active;
            h.app.detach_tab(&h.ctx, idx);
            let vp_id3 = h.app.detached[0].viewport_id;
            h.frame(vec![]);
            h.frame(vec![]);
            let close_pos = egui::pos2(
                900.0 - TITLEBAR_RESIZE_INSET - TITLEBAR_BUTTON_WIDTH * 0.5,
                14.0,
            );
            h.click_in_child(vp_id3, close_pos);
            assert!(
                h.app.detached.is_empty(),
                "custom titlebar close must re-attach detached tab"
            );
            assert_eq!(h.app.tabs.len(), 2);
            assert_eq!(h.app.tabs[h.app.active].id, file_tab_id);
        }
    }
}

#[test]
fn detached_tab_actions_and_ctrl_n_open_new_tabs_in_main_window() {
    let dir = tempfile::tempdir().unwrap();
    let left_dir = dir.path().join("left");
    let right_dir = dir.path().join("right");
    std::fs::create_dir_all(&left_dir).unwrap();
    std::fs::create_dir_all(&right_dir).unwrap();
    std::fs::write(left_dir.join("only.txt"), "left\n").unwrap();
    std::fs::write(right_dir.join("only.txt"), "right\n").unwrap();

    let mut h = ImmediateViewportHarness::new(
        LaunchTarget::Dirs {
            left: left_dir,
            right: right_dir,
        },
        2,
        false,
    );
    // Detach the DirDiff tab (index 0); main window keeps the Launcher tab.
    h.app.detach_tab(&h.ctx, 0);
    assert_eq!(h.app.tabs.len(), 1);
    assert_eq!(h.app.detached.len(), 1);
    let vp_id = h.app.detached[0].viewport_id;

    // Wait for background DirDiff scan to finish, select the file row, and press Enter.
    for _ in 0..200 {
        h.queue_child_events(vp_id, vec![key_press_event(Key::ArrowDown, Modifiers::NONE)]);
        h.frame(vec![]);
        if matches!(
            &h.app.detached[0].entry.kind,
            Tab::DirDiff(t) if t.list_selected_for_test().is_some()
        ) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    h.queue_child_events(vp_id, vec![key_press_event(Key::Enter, Modifiers::NONE)]);
    let open_out = h.frame(vec![]);
    let root_cmds = &open_out.viewport_output[&egui::ViewportId::ROOT].commands;
    assert!(
        root_cmds.contains(&egui::ViewportCommand::Focus),
        "opening a foreground tab from a detached window must focus the main window"
    );

    assert_eq!(
        h.app.detached.len(),
        1,
        "DirDiff tab stays in its detached window"
    );
    assert_eq!(
        h.app.tabs.len(),
        2,
        "opening a diff from a detached DirDiff must add a tab to the main window"
    );
    assert!(matches!(h.app.tabs[h.app.active].kind, Tab::FileDiff(_)));

    // Shift+Enter (Open in Background) queues a deferred tab without stealing focus.
    h.queue_child_events(vp_id, vec![key_press_event(Key::Enter, Modifiers::SHIFT)]);
    let bg_out = h.frame(vec![]);
    let bg_root_cmds = &bg_out.viewport_output[&egui::ViewportId::ROOT].commands;
    assert!(
        !bg_root_cmds.contains(&egui::ViewportCommand::Focus),
        "opening a background tab should not steal focus to the main window"
    );
    assert_eq!(h.app.tabs.len(), 3);

    // Ctrl+N inside the detached window opens a new Launcher tab in the main window and focuses it.
    h.queue_child_events(vp_id, vec![key_press_event(Key::N, Modifiers::COMMAND)]);
    let new_tab_out = h.frame(vec![]);
    assert!(
        new_tab_out.viewport_output[&egui::ViewportId::ROOT]
            .commands
            .contains(&egui::ViewportCommand::Focus)
    );
    assert_eq!(h.app.tabs.len(), 4);
    assert!(matches!(h.app.tabs[h.app.active].kind, Tab::Launcher(_)));
}

#[test]
fn detached_ctrl_w_prompts_on_unsaved_edits_and_closes_when_confirmed_or_clean() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a.txt");
    let b = dir.path().join("b.txt");
    std::fs::write(&a, "before\n").unwrap();
    std::fs::write(&b, "right\n").unwrap();
    let target = LaunchTarget::Files {
        paths: vec![a, b.clone()],
        labels: Vec::new(),
        output: None,
    };
    let mut h = ImmediateViewportHarness::new(target, 2, false);
    h.wait_for_file_diff_loaded(0);

    // Type into the focused right pane to dirty it, then detach.
    h.frame(vec![egui::Event::Text("saved ".into())]);
    assert!(h.app.tabs[0].kind.has_unsaved());
    h.app.detach_tab(&h.ctx, 0);
    let vp_id = h.app.detached[0].viewport_id;
    h.frame(vec![]);

    // Ctrl+W on dirty detached tab opens the per-tab confirmation modal inside it.
    h.queue_child_events(vp_id, vec![key_press_event(Key::W, Modifiers::COMMAND)]);
    h.frame(vec![]);
    h.frame(vec![]);
    assert_eq!(h.app.detached.len(), 1);
    assert!(h.app.detached[0].pending_close);
    assert!(!h.app.allow_close);

    // Cancel keeps the detached tab open.
    let cancel_pos = h
        .child_label_center(vp_id, "Cancel")
        .expect("unsaved dialog should appear inside detached viewport");
    h.click_in_child(vp_id, cancel_pos);
    assert_eq!(h.app.detached.len(), 1);
    assert!(!h.app.detached[0].pending_close);

    // Ctrl+W -> Save & Close writes edits to disk and closes only the detached tab.
    h.queue_child_events(vp_id, vec![key_press_event(Key::W, Modifiers::COMMAND)]);
    h.frame(vec![]);
    h.frame(vec![]);
    let save_pos = h
        .child_label_center(vp_id, "Save & Close")
        .expect("Save & Close button should be shown");
    h.click_in_child(vp_id, save_pos);
    assert!(h.app.detached.is_empty());
    assert!(!h.app.allow_close, "closing detached tab must not quit main app");
    assert_eq!(std::fs::read_to_string(&b).unwrap(), "saved right\n");

    // Clean detached tab closes immediately on Ctrl+W.
    h.app.push_launcher_tab();
    h.app.detach_tab(&h.ctx, 1);
    let vp_clean = h.app.detached[0].viewport_id;
    h.frame(vec![]);
    h.queue_child_events(vp_clean, vec![key_press_event(Key::W, Modifiers::COMMAND)]);
    h.frame(vec![]);
    assert!(h.app.detached.is_empty());
    assert!(!h.app.allow_close);
}

#[test]
fn closing_last_main_tab_with_detached_tabs_replaces_non_launcher_with_launcher() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a.txt");
    let b = dir.path().join("b.txt");
    std::fs::write(&a, "one\n").unwrap();
    std::fs::write(&b, "two\n").unwrap();
    let target = LaunchTarget::Files {
        paths: vec![a, b],
        labels: Vec::new(),
        output: None,
    };
    let mut h = ImmediateViewportHarness::new(target, 2, false);
    // Detach the Launcher tab (index 1); main window has only the FileDiff tab.
    h.app.detach_tab(&h.ctx, 1);
    assert_eq!(h.app.tabs.len(), 1);
    assert!(matches!(h.app.tabs[0].kind, Tab::FileDiff(_)));
    assert_eq!(h.app.detached.len(), 1);

    // Ctrl+W on the last non-Launcher tab in the main window replaces it with a
    // blank Launcher instead of quitting and destroying the detached window.
    h.frame(vec![key_press_event(Key::W, Modifiers::COMMAND)]);
    assert!(!h.app.allow_close);
    assert_eq!(h.app.tabs.len(), 1);
    assert!(matches!(h.app.tabs[0].kind, Tab::Launcher(_)));
    assert_eq!(h.app.detached.len(), 1);

    // Ctrl+W again on the sole Launcher tab sends Close to ROOT.
    let out = h.frame(vec![key_press_event(Key::W, Modifiers::COMMAND)]);
    let root_cmds = &out.viewport_output[&egui::ViewportId::ROOT].commands;
    assert!(root_cmds.contains(&egui::ViewportCommand::Close));
}

#[test]
fn quitting_main_window_checks_and_saves_unsaved_edits_in_detached_tabs() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a.txt");
    let b = dir.path().join("b.txt");
    std::fs::write(&a, "orig\n").unwrap();
    std::fs::write(&b, "other\n").unwrap();
    let target = LaunchTarget::Files {
        paths: vec![a, b.clone()],
        labels: Vec::new(),
        output: None,
    };
    let mut h = ImmediateViewportHarness::new(target, 2, false);
    h.wait_for_file_diff_loaded(0);

    h.frame(vec![egui::Event::Text("dirty ".into())]);
    assert!(h.app.tabs[0].kind.has_unsaved());
    h.app.detach_tab(&h.ctx, 0);
    assert!(!h.app.tabs[0].kind.has_unsaved());
    assert!(h.app.detached[0].entry.kind.has_unsaved());

    // Closing ROOT cancels close and triggers pending_quit because a detached tab is dirty.
    let out = h.frame_with_root_close(vec![], true);
    let root_cmds = &out.viewport_output[&egui::ViewportId::ROOT].commands;
    assert!(root_cmds.contains(&egui::ViewportCommand::CancelClose));
    assert!(h.app.pending_quit);
    assert!(!h.app.allow_close);

    // Clicking "Save All & Quit" saves the detached tab and allows shutdown.
    let out = h.frame(vec![]);
    let save_all = find_label_center(&out.shapes, "Save All & Quit")
        .expect("global quit dialog should offer Save All & Quit");
    h.frame(vec![
        egui::Event::PointerMoved(save_all),
        egui::Event::PointerButton {
            pos: save_all,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: Modifiers::NONE,
        },
    ]);
    h.frame(vec![
        egui::Event::PointerMoved(save_all),
        egui::Event::PointerButton {
            pos: save_all,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: Modifiers::NONE,
        },
    ]);
    assert!(h.app.allow_close);
    assert_eq!(std::fs::read_to_string(&b).unwrap(), "dirty other\n");
}

#[test]
fn alt_enter_detaches_and_reattaches_tabs_and_respects_guards() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a.txt");
    let b = dir.path().join("b.txt");
    std::fs::write(&a, "left\n").unwrap();
    std::fs::write(&b, "right\n").unwrap();
    let target = LaunchTarget::Files {
        paths: vec![a, b.clone()],
        labels: Vec::new(),
        output: None,
    };
    let mut h = ImmediateViewportHarness::new(target, 2, false);
    h.wait_for_file_diff_loaded(0);
    h.frame(vec![egui::Event::Text("edited ".into())]);
    assert!(h.app.tabs[0].kind.has_unsaved());
    let file_tab_id = h.app.tabs[0].id;

    // While Settings is open, Alt+Enter must not detach the tab underneath.
    h.app.open_settings_dialog(&h.ctx);
    h.frame(vec![key_press_event(Key::Enter, Modifiers::ALT)]);
    assert_eq!(h.app.tabs.len(), 2);
    assert!(h.app.detached.is_empty());
    h.app.settings_dialog.close();
    h.frame(vec![]);

    // Alt+Enter in the main window detaches the active tab without inserting a newline.
    h.frame(vec![key_press_event(Key::Enter, Modifiers::ALT)]);
    assert_eq!(h.app.tabs.len(), 1);
    assert_eq!(h.app.detached.len(), 1);
    assert_eq!(h.app.detached[0].entry.id, file_tab_id);
    let vp_id = h.app.detached[0].viewport_id;
    h.frame(vec![]);

    // Alt+Enter in the main window with only one tab remaining is a no-op.
    h.frame(vec![key_press_event(Key::Enter, Modifiers::ALT)]);
    assert_eq!(h.app.tabs.len(), 1);
    assert_eq!(h.app.detached.len(), 1);

    // While a modal is open inside the detached window, Alt+Enter must not reattach it.
    h.app.detached[0].pending_close = true;
    h.queue_child_events(vp_id, vec![key_press_event(Key::Enter, Modifiers::ALT)]);
    h.frame(vec![]);
    assert_eq!(h.app.detached.len(), 1);
    h.app.detached[0].pending_close = false;
    h.frame(vec![]);

    // Alt+Enter in the detached window moves the tab back to the main window intact.
    h.queue_child_events(vp_id, vec![key_press_event(Key::Enter, Modifiers::ALT)]);
    let out = h.frame(vec![]);
    assert!(h.app.detached.is_empty());
    assert_eq!(h.app.tabs.len(), 2);
    assert_eq!(h.app.tabs[h.app.active].id, file_tab_id);
    assert!(h.app.tabs[h.app.active].kind.has_unsaved());
    assert!(
        out.viewport_output[&egui::ViewportId::ROOT]
            .commands
            .contains(&egui::ViewportCommand::Focus),
        "reattaching with Alt+Enter must focus the main window"
    );
    if let Tab::FileDiff(tab) = &mut h.app.tabs[h.app.active].kind {
        assert!(tab.save_all());
    } else {
        panic!("expected reattached FileDiff tab");
    }
    assert_eq!(
        std::fs::read_to_string(&b).unwrap(),
        "edited right\n",
        "Alt+Enter detach/reattach must not leak a newline into the focused editor"
    );
}

#[test]
fn alt_enter_during_tab_drag_stops_egui_drag_without_resurrecting_it() {
    let mut h = TabBarHarness::new(3, TabBarPosition::Top);
    let ids = h.ids();
    let start = h.tab_rect(ids[1]).center();
    let moved = egui::pos2(start.x + 25.0, start.y);

    h.button(start, egui::PointerButton::Primary, true);
    h.move_to(moved);
    assert!(h.app.tab_drag.is_some());
    assert!(h.ctx.is_being_dragged(super::tab_bar::tab_item_id(ids[1])));

    // Detach active tab 0 via Alt+Enter while dragging tab 1: must cancel the
    // drag and not immediately resurrect it later in the same frame.
    h.frame(vec![
        egui::Event::PointerMoved(moved),
        key_press_event(Key::Enter, Modifiers::ALT),
    ]);
    assert_eq!(h.app.detached.len(), 1);
    assert_eq!(h.app.detached[0].entry.id, ids[0]);
    assert!(
        h.app.tab_drag.is_none(),
        "Alt+Enter must cancel an in-progress tab drag without resurrecting it"
    );
    assert!(!h.ctx.is_being_dragged(super::tab_bar::tab_item_id(ids[1])));
}

#[test]
fn detached_embedded_fallback_renders_window_and_reattaches_on_move_back() {
    let mut h = TabBarHarness::new(2, TabBarPosition::Top);
    let ids = h.ids();
    h.app.detach_tab(&h.ctx, 1);
    assert_eq!(h.app.detached.len(), 1);
    h.frame(vec![]);
    let out = h.frame(vec![]);

    let move_btn = find_label_center(&out.shapes, "Move to main window")
        .expect("embedded fallback window should show Move to main window");
    h.click(move_btn);
    assert!(h.app.detached.is_empty());
    assert_eq!(h.ids(), ids);
    assert_eq!(h.app.tabs[h.app.active].id, ids[1]);
}

#[test]
fn detached_window_actions_respect_main_window_modal_and_pending_quit() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a.txt");
    let b = dir.path().join("b.txt");
    std::fs::write(&a, "one\n").unwrap();
    std::fs::write(&b, "two\n").unwrap();
    let target = LaunchTarget::Files {
        paths: vec![a, b.clone()],
        labels: Vec::new(),
        output: None,
    };
    let mut h = ImmediateViewportHarness::new(target, 2, false);
    h.wait_for_file_diff_loaded(0);
    h.frame(vec![egui::Event::Text("x".into())]);
    assert!(h.app.tabs[0].kind.has_unsaved());

    // Detach the Launcher tab (index 1); open per-tab unsaved modal on main tab 0.
    h.app.detach_tab(&h.ctx, 1);
    let vp_id = h.app.detached[0].viewport_id;
    h.app.pending_close_id = Some(h.app.tabs[0].id);
    h.frame(vec![]);

    // Ctrl+N and Alt+S / Ctrl+? from the detached window must not steal focus
    // away from the main window's modal or open Settings behind it.
    h.queue_child_events(vp_id, vec![key_press_event(Key::N, Modifiers::COMMAND)]);
    h.frame(vec![]);
    assert_eq!(h.app.tabs.len(), 2);
    assert_eq!(h.app.active, 0, "main modal tab must remain active");

    #[cfg(target_os = "macos")]
    let settings_key = key_press_event(Key::Comma, Modifiers::COMMAND);
    #[cfg(not(target_os = "macos"))]
    let settings_key = key_press_event(Key::S, Modifiers::ALT);
    h.queue_child_events(vp_id, vec![settings_key]);
    h.frame(vec![]);
    assert!(
        !h.app.settings_dialog.open,
        "Settings must not open while a main-window modal is active"
    );

    // Reattaching while a main modal is open inserts in the background without
    // displacing the modal tab.
    h.state.borrow_mut().pending_close.insert(vp_id);
    h.frame(vec![]);
    assert!(h.app.detached.is_empty());
    assert_eq!(h.app.tabs.len(), 3);
    assert_eq!(h.app.active, 0);

    // Dismiss the main modal, detach the dirty file tab, trigger pending_quit,
    // and confirm OS Close on the detached window is ignored during pending_quit.
    h.app.pending_close_id = None;
    h.app.detach_tab(&h.ctx, 0);
    let dirty_vp = h.app.detached[0].viewport_id;
    h.app.detached[0].pending_close = true;
    h.frame_with_root_close(vec![], true);
    assert!(h.app.pending_quit);

    h.state.borrow_mut().pending_close.insert(dirty_vp);
    h.frame(vec![]);
    assert_eq!(
        h.app.detached.len(),
        1,
        "OS close on detached window must not reattach while pending_quit is active"
    );

    // Save All & Quit clears stale detached.pending_close and saves the detached tab.
    let out = h.frame(vec![]);
    let save_all = find_label_center(&out.shapes, "Save All & Quit").unwrap();
    h.frame(vec![
        egui::Event::PointerMoved(save_all),
        egui::Event::PointerButton {
            pos: save_all,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: Modifiers::NONE,
        },
    ]);
    h.frame(vec![
        egui::Event::PointerMoved(save_all),
        egui::Event::PointerButton {
            pos: save_all,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: Modifiers::NONE,
        },
    ]);
    assert!(h.app.allow_close);
    assert!(!h.app.detached[0].pending_close);
    assert_eq!(std::fs::read_to_string(&b).unwrap(), "xtwo\n");
}

#[test]
fn detached_window_shortcuts_handle_fullscreen_maximize_zoom_and_quit() {
    let mut h = ImmediateViewportHarness::new(LaunchTarget::Empty, 2, false);
    h.app.detach_tab(&h.ctx, 1);
    let vp_id = h.app.detached[0].viewport_id;
    h.frame(vec![]);

    h.queue_child_events(vp_id, vec![key_press_event(Key::F11, Modifiers::NONE)]);
    h.frame(vec![]);
    assert!(h.app.detached[0].display.is_fullscreen);

    h.queue_child_events(vp_id, vec![key_press_event(Key::X, Modifiers::ALT)]);
    h.frame(vec![]);
    assert!(!h.app.detached[0].display.is_fullscreen);
    assert!(h.app.detached[0].display.is_maximized);

    h.queue_child_events(vp_id, vec![key_press_event(Key::Equals, Modifiers::COMMAND)]);
    h.frame(vec![]);
    h.frame(vec![]);
    assert!((h.app.settings.ui_zoom - 1.1).abs() < 1e-5);

    let out = {
        h.queue_child_events(vp_id, vec![key_press_event(Key::Q, Modifiers::COMMAND)]);
        h.frame(vec![])
    };
    let root_cmds = &out.viewport_output[&egui::ViewportId::ROOT].commands;
    assert!(root_cmds.contains(&egui::ViewportCommand::Close));
}

#[test]
fn detached_embedded_fallback_renders_unsaved_modal_instead_of_freezing() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a.txt");
    let b = dir.path().join("b.txt");
    std::fs::write(&a, "one\n").unwrap();
    std::fs::write(&b, "two\n").unwrap();
    let target = LaunchTarget::Files {
        paths: vec![a, b],
        labels: Vec::new(),
        output: None,
    };
    let mut h = TabBarHarness::with_first_tab(target, 2, TabBarPosition::Top);
    for _ in 0..200 {
        h.frame(vec![]);
        if matches!(&h.app.tabs[0].kind, Tab::FileDiff(t) if !t.is_loading()) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    h.frame(vec![egui::Event::Text("edit".into())]);
    assert!(h.app.tabs[0].kind.has_unsaved());

    h.app.detach_tab(&h.ctx, 0);
    h.app.detached[0].pending_close = true;
    h.frame(vec![]);
    let out = h.frame(vec![]);

    let discard = find_label_center(&out.shapes, "Discard")
        .expect("embedded detached window must render its unsaved-changes modal");
    h.click(discard);
    assert!(h.app.detached.is_empty());
}

#[test]
fn detached_launcher_opens_target_in_main_window_and_keeps_detached_launcher() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a.txt");
    let b = dir.path().join("b.txt");
    std::fs::write(&a, "left\n").unwrap();
    std::fs::write(&b, "right\n").unwrap();

    let mut h = ImmediateViewportHarness::new(LaunchTarget::Empty, 2, false);
    if let Tab::Launcher(state) = &mut h.app.tabs[1].kind {
        state.mode = LauncherMode::TwoWayFile;
        state.path_a = a.display().to_string();
        state.path_b = b.display().to_string();
    }
    h.app.detach_tab(&h.ctx, 1);
    let vp_id = h.app.detached[0].viewport_id;
    h.frame(vec![]);
    h.frame(vec![]);

    let compare_pos = h
        .child_label_center(vp_id, "Compare")
        .expect("detached launcher should show Compare button");
    h.click_in_child(vp_id, compare_pos);

    assert_eq!(
        h.app.detached.len(),
        1,
        "detached launcher should stay open after launching comparison"
    );
    assert!(matches!(h.app.detached[0].entry.kind, Tab::Launcher(_)));
    assert_eq!(h.app.tabs.len(), 2);
    assert_eq!(h.app.active, 1);
    assert!(matches!(h.app.tabs[0].kind, Tab::Launcher(_)));
    assert!(matches!(h.app.tabs[1].kind, Tab::FileDiff(_)));

    // Subsequent frame in the surviving detached launcher remains interactive:
    // clicking Compare again opens a second tab, and Ctrl+W closes the detached launcher.
    h.frame(vec![]);
    let compare_pos_2 = h
        .child_label_center(vp_id, "Compare")
        .expect("surviving detached launcher should keep rendering Compare button");
    h.click_in_child(vp_id, compare_pos_2);
    assert_eq!(h.app.detached.len(), 1);
    assert_eq!(h.app.tabs.len(), 3);
    assert_eq!(h.app.active, 2);
    assert!(matches!(h.app.tabs[2].kind, Tab::FileDiff(_)));

    h.queue_child_events(vp_id, vec![key_press_event(Key::W, Modifiers::COMMAND)]);
    h.frame(vec![]);
    assert!(h.app.detached.is_empty());
    assert_eq!(h.app.tabs.len(), 3);
}

#[test]
fn detached_context_menu_is_viewport_scoped_and_does_not_ghost_reopen_on_reattach() {
    let dir = tempfile::tempdir().unwrap();
    let left_dir = dir.path().join("left");
    let right_dir = dir.path().join("right");
    std::fs::create_dir_all(&left_dir).unwrap();
    std::fs::create_dir_all(&right_dir).unwrap();
    std::fs::write(left_dir.join("row.txt"), "a\n").unwrap();
    std::fs::write(right_dir.join("row.txt"), "b\n").unwrap();

    let mut h = ImmediateViewportHarness::new(
        LaunchTarget::Dirs {
            left: left_dir,
            right: right_dir,
        },
        2,
        false,
    );
    h.app.detach_tab(&h.ctx, 0);
    let vp_id = h.app.detached[0].viewport_id;

    // Wait for scan and open the row's context menu via F10 inside the detached viewport.
    for _ in 0..200 {
        h.queue_child_events(vp_id, vec![key_press_event(Key::ArrowDown, Modifiers::NONE)]);
        h.frame(vec![]);
        if matches!(
            &h.app.detached[0].entry.kind,
            Tab::DirDiff(t) if t.list_selected_for_test().is_some()
        ) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    h.queue_child_events(vp_id, vec![key_press_event(Key::F10, Modifiers::NONE)]);
    h.frame(vec![]);
    h.frame(vec![]);
    assert!(
        h.child_label_center(vp_id, "Open Diff").is_some(),
        "context menu should be open in detached viewport"
    );

    // Reattach via OS Close while the context menu is open; it must not ghost-reopen in ROOT.
    h.state.borrow_mut().pending_close.insert(vp_id);
    h.frame(vec![]);
    assert!(h.app.detached.is_empty());
    let root_out = h.frame(vec![]);
    assert!(
        find_label_center(&root_out.shapes, "Open Diff").is_none(),
        "detached viewport context menu must not ghost-reopen in main window"
    );
}

#[test]
fn detached_window_alt_drag_moves_resizes_and_suppresses_widget_clicks() {
    let mut h = ImmediateViewportHarness::new(LaunchTarget::Empty, 2, true);
    h.app.alt_drag.enabled = true;
    h.app.detach_tab(&h.ctx, 1);
    let vp_id = h.app.detached[0].viewport_id;
    h.frame(vec![]);
    h.frame(vec![]);

    // Alt+Primary over the "Move to main window" button starts a window drag
    // and suppresses the click so the button underneath does not trigger.
    let move_btn = h
        .child_label_center(vp_id, "Move to main window")
        .expect("Move to main window button should be rendered");
    h.queue_child_events(
        vp_id,
        vec![
            egui::Event::PointerMoved(move_btn),
            egui::Event::PointerButton {
                pos: move_btn,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: Modifiers::ALT,
            },
        ],
    );
    let out = h.frame(vec![]);
    assert!(
        out.viewport_output[&vp_id]
            .commands
            .contains(&egui::ViewportCommand::StartDrag),
        "Alt+Primary in detached window must emit ViewportCommand::StartDrag"
    );
    assert_eq!(
        h.app.detached.len(),
        1,
        "Alt+Primary must be suppressed before reaching widgets underneath"
    );

    // Matching release is also suppressed.
    h.queue_child_events(
        vp_id,
        vec![egui::Event::PointerButton {
            pos: move_btn,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: Modifiers::ALT,
        }],
    );
    h.frame(vec![]);
    assert_eq!(h.app.detached.len(), 1);

    // Alt+Secondary in the bottom-right third emits BeginResize(SouthEast).
    let br = egui::pos2(800.0, 520.0);
    h.queue_child_events(
        vp_id,
        vec![
            egui::Event::PointerMoved(br),
            egui::Event::PointerButton {
                pos: br,
                button: egui::PointerButton::Secondary,
                pressed: true,
                modifiers: Modifiers::ALT,
            },
        ],
    );
    let out = h.frame(vec![]);
    assert!(
        out.viewport_output[&vp_id]
            .commands
            .contains(&egui::ViewportCommand::BeginResize(
                egui::viewport::ResizeDirection::SouthEast
            )),
        "Alt+Secondary in detached window must emit ViewportCommand::BeginResize"
    );

    // Alt+Secondary is blocked while the detached window is maximized or fullscreen.
    h.app.detached[0].display.is_maximized = true;
    h.queue_child_events(
        vp_id,
        vec![
            egui::Event::PointerMoved(br),
            egui::Event::PointerButton {
                pos: br,
                button: egui::PointerButton::Secondary,
                pressed: true,
                modifiers: Modifiers::ALT,
            },
        ],
    );
    let out = h.frame(vec![]);
    assert!(
        !out.viewport_output[&vp_id]
            .commands
            .iter()
            .any(|c| matches!(c, egui::ViewportCommand::BeginResize(_))),
        "Alt+Secondary must not resize a maximized detached window"
    );
    h.app.detached[0].display.is_maximized = false;

    // When alt_drag is disabled, Alt+Primary does not emit StartDrag.
    h.app.alt_drag.enabled = false;
    h.queue_child_events(
        vp_id,
        vec![
            egui::Event::PointerMoved(br),
            egui::Event::PointerButton {
                pos: br,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: Modifiers::ALT,
            },
        ],
    );
    let out = h.frame(vec![]);
    assert!(
        !out.viewport_output[&vp_id]
            .commands
            .contains(&egui::ViewportCommand::StartDrag)
    );
}

#[test]
fn opening_tab_from_detached_window_unminimizes_and_focuses_minimized_main_window() {
    let mut h = ImmediateViewportHarness::new(LaunchTarget::Empty, 2, false);
    h.app.detach_tab(&h.ctx, 1);
    let vp_id = h.app.detached[0].viewport_id;
    h.frame(vec![]);

    // Simulate a minimized ROOT window while Ctrl+N runs in the detached window.
    h.time += 0.05;
    h.state.borrow_mut().time = h.time;
    h.queue_child_events(vp_id, vec![key_press_event(Key::N, Modifiers::COMMAND)]);
    let mut viewports = egui::ViewportIdMap::default();
    viewports.insert(
        egui::ViewportId::ROOT,
        egui::ViewportInfo {
            focused: Some(false),
            minimized: Some(true),
            ..Default::default()
        },
    );
    let root_input = egui::RawInput {
        viewport_id: egui::ViewportId::ROOT,
        viewports,
        screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, h.size)),
        time: Some(h.time),
        ..Default::default()
    };
    let app = &mut h.app;
    let out = h.ctx.run(root_input, |ctx| app.update_ui(ctx));
    let cmds = &out.viewport_output[&egui::ViewportId::ROOT].commands;
    let unmin_idx = cmds
        .iter()
        .position(|c| *c == egui::ViewportCommand::Minimized(false))
        .expect("minimized main window should be restored");
    let focus_idx = cmds
        .iter()
        .position(|c| *c == egui::ViewportCommand::Focus)
        .expect("main window should be focused");
    assert!(unmin_idx < focus_idx);
}

#[test]
fn text_gamma_updates_visuals_and_font_generation_per_theme_polarity() {
    use crate::settings::TextGammaSettings;
    use eframe::egui::epaint::AlphaFromCoverage;

    let ctx = egui::Context::default();
    let settings = Settings {
        theme: ThemeId::Light,
        text_gamma: TextGammaSettings {
            light_color: 0.6,
            dark_color: 1.4,
            light_font_coverage: 0.7,
            dark_font_coverage: 0.5,
        },
        ..Settings::default()
    };
    let mut app = ContraApp::new(
        &ctx,
        LaunchTarget::Empty,
        LoadedSettings {
            settings,
            load_failed: true,
        },
        1.0,
    );

    // Startup visuals apply light polarity gamma while preserving light backgrounds.
    let startup_vis = ctx.style().visuals.clone();
    let base_light = Palette::for_theme(ThemeId::Light);
    let gamma_light = base_light.clone().with_text_color_gamma(0.6);
    assert_eq!(
        startup_vis.text_alpha_from_coverage,
        AlphaFromCoverage::Gamma(0.7)
    );
    assert_eq!(
        startup_vis.widgets.noninteractive.fg_stroke.color,
        gamma_light.editor_text
    );
    assert_eq!(startup_vis.extreme_bg_color, base_light.editor_bg);
    assert_eq!(startup_vis.panel_fill, base_light.gutter_bg);

    // Adjusting light_color via Settings updates text fg_stroke without bumping font_generation;
    // adjusting light_font_coverage updates text_alpha_from_coverage AND bumps font_generation.
    app.settings_dialog.open();
    let _ = ctx.run(egui::RawInput::default(), |ctx| app.update_ui(ctx));
    let mut color_changed = false;
    let mut cov_changed = false;
    for _ in 0..20 {
        let mut tab_raw = egui::RawInput {
            events: vec![key_press_event(Key::Tab, Modifiers::NONE)],
            ..Default::default()
        };
        app.settings_dialog.preprocess_raw_input(&ctx, &mut tab_raw);
        let _ = ctx.run(tab_raw, |ctx| app.update_ui(ctx));
        if ctx.memory(|m| m.focused()) == Some(egui::Id::new("contra_settings_active_tab")) {
            continue;
        }
        let prev_color = app.settings.text_gamma.light_color;
        let prev_cov = app.settings.text_gamma.light_font_coverage;
        let gen_before = app.font_generation;
        let mut arrow_raw = egui::RawInput {
            events: vec![key_press_event(Key::ArrowLeft, Modifiers::NONE)],
            ..Default::default()
        };
        app.settings_dialog.preprocess_raw_input(&ctx, &mut arrow_raw);
        let _ = ctx.run(arrow_raw, |ctx| app.update_ui(ctx));
        if (app.settings.text_gamma.light_color - prev_color).abs() > 1e-4 {
            color_changed = true;
            assert_eq!(
                app.font_generation, gen_before,
                "text_color_gamma change must not unnecessarily rebuild font atlas"
            );
            let expected_fg = Palette::for_theme(ThemeId::Light)
                .with_text_color_gamma(app.settings.text_gamma.light_color)
                .editor_text;
            assert_eq!(
                ctx.style().visuals.widgets.noninteractive.fg_stroke.color,
                expected_fg
            );
            assert_eq!(ctx.style().visuals.extreme_bg_color, base_light.editor_bg);
        }
        if (app.settings.text_gamma.light_font_coverage - prev_cov).abs() > 1e-4 {
            cov_changed = true;
            assert_eq!(
                app.font_generation,
                gen_before.wrapping_add(1),
                "font coverage gamma change must bump font_generation"
            );
            assert_eq!(
                ctx.style().visuals.text_alpha_from_coverage,
                AlphaFromCoverage::Gamma(app.settings.text_gamma.light_font_coverage)
            );
        }
        if color_changed && cov_changed {
            break;
        }
    }
    assert!(color_changed, "should adjust light_color via Settings slider");
    assert!(cov_changed, "should adjust light_font_coverage via Settings slider");

    // Switching from Light to Dark theme switches visuals to the Dark polarity's independent
    // gamma values and bumps font_generation because AlphaFromCoverage changes.
    let gen_before_switch = app.font_generation;
    // Focus Theme swatch grid (stop 2 on UI tab), step left from Light -> Dark, and press Enter.
    let swatch_id = {
        ctx.memory_mut(|m| m.request_focus(egui::Id::new("contra_settings_active_tab")));
        let _ = ctx.run(egui::RawInput::default(), |ctx| app.update_ui(ctx));
        for _ in 0..2 {
            let mut tab_raw = egui::RawInput {
                events: vec![key_press_event(Key::Tab, Modifiers::NONE)],
                ..Default::default()
            };
            app.settings_dialog.preprocess_raw_input(&ctx, &mut tab_raw);
            let _ = ctx.run(tab_raw, |ctx| app.update_ui(ctx));
        }
        ctx.memory(|m| m.focused()).unwrap()
    };
    ctx.memory_mut(|m| m.request_focus(swatch_id));
    let _ = ctx.run(egui::RawInput::default(), |ctx| app.update_ui(ctx));
    for key in [Key::ArrowLeft, Key::Enter] {
        let mut raw = egui::RawInput {
            events: vec![key_press_event(key, Modifiers::NONE)],
            ..Default::default()
        };
        app.settings_dialog.preprocess_raw_input(&ctx, &mut raw);
        let _ = ctx.run(raw, |ctx| app.update_ui(ctx));
    }
    assert_eq!(app.settings.theme, ThemeId::Dark);
    assert_eq!(
        app.font_generation,
        gen_before_switch.wrapping_add(1),
        "switching polarity with different AlphaFromCoverage must bump font_generation"
    );
    let dark_vis = ctx.style().visuals.clone();
    let base_dark = Palette::for_theme(ThemeId::Dark);
    let gamma_dark = base_dark.clone().with_text_color_gamma(1.4);
    assert_eq!(
        dark_vis.text_alpha_from_coverage,
        AlphaFromCoverage::Gamma(0.5)
    );
    assert_eq!(
        dark_vis.widgets.noninteractive.fg_stroke.color,
        gamma_dark.editor_text
    );
    assert_eq!(dark_vis.extreme_bg_color, base_dark.editor_bg);
}

fn find_shape_text_center(shape: &egui::epaint::Shape, needle: &str) -> Option<egui::Pos2> {
    match shape {
        egui::epaint::Shape::Vec(children) => children
            .iter()
            .find_map(|c| find_shape_text_center(c, needle)),
        egui::epaint::Shape::Text(text) if text.galley.text() == needle => {
            Some(shape.visual_bounding_rect().center())
        }
        _ => None,
    }
}

#[test]
fn custom_titlebar_system_menu_handles_icon_right_click_alt_space_and_actions() {
    use eframe::App as _;

    let ctx = egui::Context::default();
    let mut app = ContraApp::new(&ctx, LaunchTarget::Empty, test_loaded_settings(), 1.0)
        .with_custom_titlebar(true);
    let screen = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(800.0, 600.0));
    let sim_time = std::cell::Cell::new(1.0_f64);
    let run_events = |app: &mut ContraApp, events: Vec<egui::Event>| {
        let t = sim_time.get();
        sim_time.set(t + 0.05);
        let mut raw = egui::RawInput {
            time: Some(t),
            screen_rect: Some(screen),
            events,
            focused: true,
            ..Default::default()
        };
        app.raw_input_hook(&ctx, &mut raw);
        ctx.run(raw, |ctx| app.update_ui(ctx))
    };
    let click_btn = |app: &mut ContraApp, pos: egui::Pos2, button: egui::PointerButton| {
        let _ = run_events(app, vec![egui::Event::PointerMoved(pos)]);
        let press_out = run_events(
            app,
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button,
                    pressed: true,
                    modifiers: Modifiers::NONE,
                },
            ],
        );
        // Simulate an intervening repaint while the mouse button is still held down
        // before release so held-press menu regressions are caught.
        let held_out = run_events(app, vec![]);
        let release_out = run_events(
            app,
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button,
                    pressed: false,
                    modifiers: Modifiers::NONE,
                },
            ],
        );
        let mut cmds = root_viewport_cmds(&press_out).to_vec();
        cmds.extend_from_slice(root_viewport_cmds(&held_out));
        cmds.extend_from_slice(root_viewport_cmds(&release_out));
        (release_out, cmds)
    };

    // Initial layout frame.
    let _ = run_events(&mut app, vec![]);

    // 1. Clicking the top-left app icon (even in the 3..4pt overlap zone) opens the
    // system menu without BeginResize, stays open while the button is held across
    // repaint frames, and closes on a second click without reopening on release.
    let icon_overlap_pos = egui::pos2(TITLEBAR_RESIZE_INSET + 0.5, TITLEBAR_RESIZE_INSET + 0.5);
    let (open_out, open_cmds) =
        click_btn(&mut app, icon_overlap_pos, egui::PointerButton::Primary);
    assert!(app.is_system_menu_open(&ctx));
    assert!(
        !open_cmds
            .iter()
            .any(|c| matches!(c, egui::ViewportCommand::BeginResize(_))),
        "clicking icon button in 3..4pt overlap zone must not trigger BeginResize"
    );
    for label in [
        "Restore",
        "Minimize",
        "Maximize",
        "Fullscreen",
        "Settings",
        "Close",
    ] {
        assert!(
            open_out
                .shapes
                .iter()
                .any(|s| find_shape_text_center(&s.shape, label).is_some()),
            "system menu should display '{label}'"
        );
    }
    let icon_pos = egui::pos2(
        TITLEBAR_RESIZE_INSET + TITLEBAR_ICON_BUTTON_WIDTH * 0.5,
        14.0,
    );
    let _ = click_btn(&mut app, icon_pos, egui::PointerButton::Primary);
    assert!(
        !app.is_system_menu_open(&ctx),
        "second click on icon must toggle the system menu closed"
    );

    // Outer 0..3pt top-left border still initiates NorthWest resize.
    let (_, nw_cmds) = click_btn(&mut app, egui::pos2(2.0, 2.0), egui::PointerButton::Primary);
    assert!(nw_cmds.contains(&egui::ViewportCommand::BeginResize(
        egui::viewport::ResizeDirection::NorthWest
    )));

    // Right-clicking the icon button also opens the system menu.
    let _ = click_btn(&mut app, icon_pos, egui::PointerButton::Secondary);
    assert!(app.is_system_menu_open(&ctx));
    let _ = run_events(&mut app, vec![key_press_event(Key::Escape, Modifiers::NONE)]);
    assert!(!app.is_system_menu_open(&ctx));

    // 2. Right-clicking the titlebar opens the menu; Maximize -> Restore updates window state.
    let bar_pos = egui::pos2(240.0, 14.0);
    let (rclick_out, _) = click_btn(&mut app, bar_pos, egui::PointerButton::Secondary);
    assert!(app.is_system_menu_open(&ctx));
    let max_item_pos = rclick_out
        .shapes
        .iter()
        .find_map(|s| find_shape_text_center(&s.shape, "Maximize"))
        .expect("Maximize item should be visible");
    let (_, max_cmds) = click_btn(&mut app, max_item_pos, egui::PointerButton::Primary);
    assert!(max_cmds.contains(&egui::ViewportCommand::Maximized(true)));
    assert!(app.is_maximized);
    assert!(!app.is_system_menu_open(&ctx));

    let (restore_menu_out, _) = click_btn(&mut app, bar_pos, egui::PointerButton::Secondary);
    let restore_item_pos = restore_menu_out
        .shapes
        .iter()
        .find_map(|s| find_shape_text_center(&s.shape, "Restore"))
        .expect("Restore item should be visible");
    let (_, restore_cmds) = click_btn(&mut app, restore_item_pos, egui::PointerButton::Primary);
    assert!(restore_cmds.contains(&egui::ViewportCommand::Maximized(false)));
    assert!(!app.is_maximized);

    // 3. Fullscreen toggles via the system menu, Alt+Space works while fullscreen, and F11 exits.
    let (fs_menu_out, _) = click_btn(&mut app, icon_pos, egui::PointerButton::Primary);
    let fs_item_pos = fs_menu_out
        .shapes
        .iter()
        .find_map(|s| find_shape_text_center(&s.shape, "Fullscreen"))
        .expect("Fullscreen item should be visible");
    let (_, fs_cmds) = click_btn(&mut app, fs_item_pos, egui::PointerButton::Primary);
    assert!(fs_cmds.contains(&egui::ViewportCommand::Fullscreen(true)));
    assert!(app.is_fullscreen);

    let fs_alt_space_out = run_events(&mut app, vec![key_press_event(Key::Space, Modifiers::ALT)]);
    assert!(app.is_system_menu_open(&ctx));
    assert!(fs_alt_space_out
        .shapes
        .iter()
        .any(|s| find_shape_text_center(&s.shape, "Exit fullscreen").is_some()));
    let _ = run_events(&mut app, vec![key_press_event(Key::Escape, Modifiers::NONE)]);
    assert!(!app.is_system_menu_open(&ctx));

    let f11_out = run_events(&mut app, vec![key_press_event(Key::F11, Modifiers::NONE)]);
    assert!(root_viewport_cmds(&f11_out).contains(&egui::ViewportCommand::Fullscreen(false)));
    assert!(!app.is_fullscreen);

    // 4. Keyboard navigation inside the Alt+Space menu activates Minimize (first enabled item
    // when unmaximized) via Enter, and ArrowDown + Enter activates Maximize.
    let _ = run_events(&mut app, vec![key_press_event(Key::Space, Modifiers::ALT)]);
    assert!(app.is_system_menu_open(&ctx));
    let min_kb_out = run_events(&mut app, vec![key_press_event(Key::Enter, Modifiers::NONE)]);
    assert!(root_viewport_cmds(&min_kb_out).contains(&egui::ViewportCommand::Minimized(true)));
    assert!(!app.is_system_menu_open(&ctx));

    let _ = run_events(&mut app, vec![key_press_event(Key::Space, Modifiers::ALT)]);
    let _ = run_events(
        &mut app,
        vec![key_press_event(Key::ArrowDown, Modifiers::NONE)],
    );
    let max_kb_out = run_events(&mut app, vec![key_press_event(Key::Enter, Modifiers::NONE)]);
    assert!(root_viewport_cmds(&max_kb_out).contains(&egui::ViewportCommand::Maximized(true)));
    assert!(app.is_maximized);
    app.restore_window(&ctx);
    let _ = run_events(&mut app, vec![]);

    // 5. Settings item opens Settings; Alt+Space + Escape over Settings dismisses only the menu.
    let (settings_menu_out, _) = click_btn(&mut app, icon_pos, egui::PointerButton::Primary);
    let settings_item_pos = settings_menu_out
        .shapes
        .iter()
        .find_map(|s| find_shape_text_center(&s.shape, "Settings"))
        .expect("Settings item should be visible");
    let _ = click_btn(&mut app, settings_item_pos, egui::PointerButton::Primary);
    assert!(app.settings_dialog.open);

    let _ = run_events(&mut app, vec![key_press_event(Key::Space, Modifiers::ALT)]);
    assert!(app.is_system_menu_open(&ctx));
    let _ = run_events(&mut app, vec![key_press_event(Key::Escape, Modifiers::NONE)]);
    assert!(!app.is_system_menu_open(&ctx));
    assert!(
        app.settings_dialog.open,
        "Escape while system menu is open must not close Settings underneath"
    );
    app.settings_dialog.close();

    // 6. Close item sends ViewportCommand::Close.
    let (close_menu_out, _) = click_btn(&mut app, icon_pos, egui::PointerButton::Primary);
    let close_item_pos = close_menu_out
        .shapes
        .iter()
        .find_map(|s| find_shape_text_center(&s.shape, "Close"))
        .expect("Close item should be visible");
    let (_, close_cmds) = click_btn(&mut app, close_item_pos, egui::PointerButton::Primary);
    assert!(close_cmds.contains(&egui::ViewportCommand::Close));

    // 7. Alt+Space does not open an in-app system menu when custom_titlebar is disabled.
    let ctx_native = egui::Context::default();
    let mut native_app = ContraApp::new(
        &ctx_native,
        LaunchTarget::Empty,
        test_loaded_settings(),
        1.0,
    );
    let _ = ctx_native.run(
        egui::RawInput {
            screen_rect: Some(screen),
            events: vec![key_press_event(Key::Space, Modifiers::ALT)],
            focused: true,
            ..Default::default()
        },
        |ctx| native_app.update_ui(ctx),
    );
    assert!(!native_app.is_system_menu_open(&ctx_native));
}

#[test]
fn detached_custom_titlebar_system_menu_opens_settings_and_reattaches() {
    let mut h = ImmediateViewportHarness::new(LaunchTarget::Empty, 2, true);
    h.app.detach_tab(&h.ctx, 1);
    h.frame(vec![]);
    let vp_id = h.app.detached[0].viewport_id;
    h.frame(vec![]);

    let icon_pos = egui::pos2(
        TITLEBAR_RESIZE_INSET + TITLEBAR_ICON_BUTTON_WIDTH * 0.5,
        14.0,
    );
    let send_child_click = |h: &mut ImmediateViewportHarness, pos: egui::Pos2| {
        h.queue_child_events(vp_id, vec![egui::Event::PointerMoved(pos)]);
        h.frame(vec![]);
        h.queue_child_events(
            vp_id,
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: Modifiers::NONE,
                },
            ],
        );
        h.frame(vec![]);
        h.queue_child_events(
            vp_id,
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: Modifiers::NONE,
                },
            ],
        );
        h.frame(vec![]);
    };

    // Open detached system menu via icon click and trigger Settings on main window.
    send_child_click(&mut h, icon_pos);
    let settings_pos = h
        .state
        .borrow()
        .outputs
        .get(&vp_id)
        .and_then(|out| {
            out.shapes
                .iter()
                .find_map(|s| find_shape_text_center(&s.shape, "Settings"))
        })
        .expect("detached system menu should show Settings");
    send_child_click(&mut h, settings_pos);
    assert!(
        h.app.settings_dialog.open,
        "detached system menu Settings item must open Settings on main window"
    );
    h.app.settings_dialog.close();
    h.frame(vec![]);

    // Reopen detached system menu via Alt+Space and reattach via "Move back to main window".
    h.queue_child_events(vp_id, vec![key_press_event(Key::Space, Modifiers::ALT)]);
    h.frame(vec![]);
    let reattach_pos = h
        .state
        .borrow()
        .outputs
        .get(&vp_id)
        .and_then(|out| {
            out.shapes
                .iter()
                .find_map(|s| find_shape_text_center(&s.shape, "Move back to main window"))
        })
        .expect("detached system menu should show 'Move back to main window'");
    send_child_click(&mut h, reattach_pos);
    assert!(
        h.app.detached.is_empty(),
        "detached system menu Close item must reattach tab to main window"
    );
    assert_eq!(h.app.tabs.len(), 2);
}

#[test]
fn reattach_restores_original_index_and_adjusts_for_removals_and_insertions() {
    let reattach_viewport = |h: &mut ImmediateViewportHarness, vp_id: egui::ViewportId| {
        h.state.borrow_mut().pending_close.insert(vp_id);
        h.frame(vec![]);
    };
    let tab_ids = |h: &ImmediateViewportHarness| -> Vec<u64> {
        h.app.tabs.iter().map(|t| t.id).collect()
    };

    // 1. Detaching from first, middle, or last slot returns the tab to that exact index.
    for detach_idx in [0usize, 1, 2] {
        let mut h = ImmediateViewportHarness::new(LaunchTarget::Empty, 3, false);
        let original = tab_ids(&h);
        h.app.detach_tab(&h.ctx, detach_idx);
        let vp_id = h.app.detached[0].viewport_id;
        h.frame(vec![]);
        reattach_viewport(&mut h, vp_id);
        assert_eq!(tab_ids(&h), original);
        assert_eq!(h.app.active, detach_idx);
    }

    // 2. Removing an attached tab shifts subsequent detached tabs left by 1
    // while leaving earlier detached tabs unchanged, regardless of reattach order.
    for reattach_later_first in [false, true] {
        let mut h = ImmediateViewportHarness::new(LaunchTarget::Empty, 5, false);
        let ids = tab_ids(&h); // [t0, t1, t2, t3, t4]
        h.app.detach_tab(&h.ctx, 3); // detach t3 (original index 3)
        h.app.detach_tab(&h.ctx, 1); // detach t1 (original index 1)
        let vp_t3 = h.app.detached[0].viewport_id;
        let vp_t1 = h.app.detached[1].viewport_id;
        assert_eq!(tab_ids(&h), vec![ids[0], ids[2], ids[4]]);

        // Remove t2 (between t1 and t3).
        h.app.force_close_tab(&h.ctx, 1);
        assert_eq!(tab_ids(&h), vec![ids[0], ids[4]]);
        assert_eq!(h.app.reattach_insert_index(ids[1]), 1);
        assert_eq!(h.app.reattach_insert_index(ids[3]), 1);
        h.frame(vec![]);

        if reattach_later_first {
            reattach_viewport(&mut h, vp_t3);
            assert_eq!(tab_ids(&h), vec![ids[0], ids[3], ids[4]]);
            assert_eq!(h.app.active, 1);
            reattach_viewport(&mut h, vp_t1);
            assert_eq!(tab_ids(&h), vec![ids[0], ids[1], ids[3], ids[4]]);
            assert_eq!(h.app.active, 1);
        } else {
            reattach_viewport(&mut h, vp_t1);
            assert_eq!(tab_ids(&h), vec![ids[0], ids[1], ids[4]]);
            assert_eq!(h.app.active, 1);
            reattach_viewport(&mut h, vp_t3);
            assert_eq!(tab_ids(&h), vec![ids[0], ids[1], ids[3], ids[4]]);
            assert_eq!(h.app.active, 2);
        }
    }

    // 3. Opening a new tab at the end keeps detached tabs (including one detached
    // from the former end) at their original indices before the newly added tab.
    let mut h = ImmediateViewportHarness::new(LaunchTarget::Empty, 3, false);
    let ids = tab_ids(&h); // [t0, t1, t2]
    h.app.detach_tab(&h.ctx, 2); // detach t2 (former last tab)
    h.app.detach_tab(&h.ctx, 0); // detach t0 (first tab)
    let vp_t2 = h.app.detached[0].viewport_id;
    let vp_t0 = h.app.detached[1].viewport_id;
    h.app.push_launcher_tab();
    let new_id = h.app.tabs.last().unwrap().id;
    assert_eq!(tab_ids(&h), vec![ids[1], new_id]);
    h.frame(vec![]);

    reattach_viewport(&mut h, vp_t2);
    assert_eq!(tab_ids(&h), vec![ids[1], ids[2], new_id]);
    assert_eq!(h.app.active, 1);
    reattach_viewport(&mut h, vp_t0);
    assert_eq!(tab_ids(&h), vec![ids[0], ids[1], ids[2], new_id]);
    assert_eq!(h.app.active, 0);

    // 4. Closing a detached tab via Ctrl+W cleans up its slot without affecting others.
    let mut h = ImmediateViewportHarness::new(LaunchTarget::Empty, 4, false);
    let ids = tab_ids(&h); // [t0, t1, t2, t3]
    h.app.detach_tab(&h.ctx, 1); // t1
    h.app.detach_tab(&h.ctx, 1); // t2
    let vp_t1 = h.app.detached[0].viewport_id;
    let vp_t2 = h.app.detached[1].viewport_id;
    h.frame(vec![]);
    h.queue_child_events(vp_t1, vec![key_press_event(Key::W, Modifiers::COMMAND)]);
    h.frame(vec![]);
    assert_eq!(h.app.detached.len(), 1);
    reattach_viewport(&mut h, vp_t2);
    assert_eq!(tab_ids(&h), vec![ids[0], ids[2], ids[3]]);
    assert_eq!(h.app.active, 1);
}

#[test]
fn reattach_preserves_relative_order_for_adjacent_detached_tabs_in_any_order() {
    for detach_right_first in [false, true] {
        for mode in [0u8, 1, 2] {
            let mut h = ImmediateViewportHarness::new(LaunchTarget::Empty, 4, false);
            let ids: Vec<u64> = h.app.tabs.iter().map(|t| t.id).collect();
            let (vp_t1, vp_t2) = if detach_right_first {
                h.app.detach_tab(&h.ctx, 2); // t2
                h.app.detach_tab(&h.ctx, 1); // t1
                (h.app.detached[1].viewport_id, h.app.detached[0].viewport_id)
            } else {
                h.app.detach_tab(&h.ctx, 1); // t1
                h.app.detach_tab(&h.ctx, 1); // t2
                (h.app.detached[0].viewport_id, h.app.detached[1].viewport_id)
            };
            h.frame(vec![]);

            match mode {
                0 => {
                    h.state.borrow_mut().pending_close.insert(vp_t1);
                    h.frame(vec![]);
                    h.state.borrow_mut().pending_close.insert(vp_t2);
                    h.frame(vec![]);
                }
                1 => {
                    h.state.borrow_mut().pending_close.insert(vp_t2);
                    h.frame(vec![]);
                    h.state.borrow_mut().pending_close.insert(vp_t1);
                    h.frame(vec![]);
                }
                _ => {
                    // Simultaneous reattach in the same frame.
                    let mut st = h.state.borrow_mut();
                    st.pending_close.insert(vp_t1);
                    st.pending_close.insert(vp_t2);
                    drop(st);
                    h.frame(vec![]);
                }
            }
            let actual: Vec<u64> = h.app.tabs.iter().map(|t| t.id).collect();
            assert_eq!(
                actual, ids,
                "adjacent detached tabs must restore original order (detach_right_first={detach_right_first}, mode={mode})"
            );
        }
    }
}

#[test]
fn reattach_adjusts_for_tab_reordering_by_move_and_keyboard() {
    let tab_ids = |h: &ImmediateViewportHarness| -> Vec<u64> {
        h.app.tabs.iter().map(|t| t.id).collect()
    };

    // Moving a later tab before a detached tab's slot shifts the detached tab right.
    let mut h = ImmediateViewportHarness::new(LaunchTarget::Empty, 4, false);
    let ids = tab_ids(&h); // [t0, t1, t2, t3]
    h.app.detach_tab(&h.ctx, 1); // detach t1 -> attached [t0, t2, t3]
    let vp_t1 = h.app.detached[0].viewport_id;
    h.app.move_tab(2, 0); // [t3, t0, t2]
    assert_eq!(tab_ids(&h), vec![ids[3], ids[0], ids[2]]);
    h.frame(vec![]);
    h.state.borrow_mut().pending_close.insert(vp_t1);
    h.frame(vec![]);
    assert_eq!(tab_ids(&h), vec![ids[3], ids[0], ids[1], ids[2]]);
    assert_eq!(h.app.active, 2);

    // Moving an earlier tab past a detached tab's slot shifts the detached tab left.
    let mut h = ImmediateViewportHarness::new(LaunchTarget::Empty, 4, false);
    let ids = tab_ids(&h); // [t0, t1, t2, t3]
    h.app.detach_tab(&h.ctx, 1); // detach t1 -> attached [t0, t2, t3]
    let vp_t1 = h.app.detached[0].viewport_id;
    h.app.move_tab(0, 2); // [t2, t3, t0]
    assert_eq!(tab_ids(&h), vec![ids[2], ids[3], ids[0]]);
    h.frame(vec![]);
    h.state.borrow_mut().pending_close.insert(vp_t1);
    h.frame(vec![]);
    assert_eq!(tab_ids(&h), vec![ids[1], ids[2], ids[3], ids[0]]);
    assert_eq!(h.app.active, 0);

    // Keyboard tab move (Shift+Ctrl+PageUp) also updates detached tab ordering.
    let mut h = ImmediateViewportHarness::new(LaunchTarget::Empty, 4, false);
    let ids = tab_ids(&h); // [t0, t1, t2, t3]
    h.app.detach_tab(&h.ctx, 1); // detach t1 -> attached [t0, t2, t3]
    let vp_t1 = h.app.detached[0].viewport_id;
    h.app.active = 1; // focus t2
    assert_eq!(h.app.tabs[h.app.active].id, ids[2]);
    h.frame(vec![key_press_event(
        Key::PageUp,
        Modifiers::COMMAND.plus(Modifiers::SHIFT),
    )]);
    assert_eq!(tab_ids(&h), vec![ids[2], ids[0], ids[3]]);
    h.state.borrow_mut().pending_close.insert(vp_t1);
    h.frame(vec![]);
    assert_eq!(tab_ids(&h), vec![ids[2], ids[0], ids[1], ids[3]]);
    assert_eq!(h.app.active, 2);
}

#[test]
fn reattach_before_active_modal_tab_keeps_modal_tab_active() {
    let mut h = ImmediateViewportHarness::new(LaunchTarget::Empty, 2, false);
    let ids: Vec<u64> = h.app.tabs.iter().map(|t| t.id).collect(); // [t0, t1]
    h.app.detach_tab(&h.ctx, 0); // detach t0 -> attached [t1], active = 0
    let vp_t0 = h.app.detached[0].viewport_id;
    h.app.pending_close_id = Some(ids[1]);
    h.frame(vec![]);

    // Reattaching t0 inserts it at index 0, so active must shift to 1 to keep t1 active.
    h.state.borrow_mut().pending_close.insert(vp_t0);
    h.frame(vec![]);
    assert!(h.app.detached.is_empty());
    assert_eq!(
        h.app.tabs.iter().map(|t| t.id).collect::<Vec<_>>(),
        vec![ids[0], ids[1]]
    );
    assert_eq!(h.app.active, 1);
    assert_eq!(h.app.tabs[h.app.active].id, ids[1]);
}

#[test]
fn reattach_after_closing_last_non_launcher_tab_places_tab_at_adjusted_index() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a.txt");
    let b = dir.path().join("b.txt");
    std::fs::write(&a, "one\n").unwrap();
    std::fs::write(&b, "two\n").unwrap();
    let target = LaunchTarget::Files {
        paths: vec![a, b],
        labels: Vec::new(),
        output: None,
    };
    let mut h = ImmediateViewportHarness::new(target, 2, false);
    let detached_id = h.app.tabs[1].id;
    h.app.detach_tab(&h.ctx, 1);
    let vp_id = h.app.detached[0].viewport_id;
    h.frame(vec![]);

    // Closing the sole non-launcher tab removes index 0 and appends a blank launcher,
    // shifting the detached tab from index 1 up to index 0.
    h.frame(vec![key_press_event(Key::W, Modifiers::COMMAND)]);
    let replacement_launcher_id = h.app.tabs[0].id;
    h.state.borrow_mut().pending_close.insert(vp_id);
    h.frame(vec![]);
    assert_eq!(
        h.app.tabs.iter().map(|t| t.id).collect::<Vec<_>>(),
        vec![detached_id, replacement_launcher_id]
    );
    assert_eq!(h.app.active, 0);
}

#[test]
fn restore_closed_tab_shortcut_and_context_menu_reopen_file_diff_at_original_position() {
    let dir = tempfile::tempdir().unwrap();
    let make_pair = |name: &str| {
        let l = dir.path().join(format!("{name}_l.txt"));
        let r = dir.path().join(format!("{name}_r.txt"));
        std::fs::write(&l, format!("{name} left\n")).unwrap();
        std::fs::write(&r, format!("{name} right\n")).unwrap();
        (l, r)
    };
    let (a_l, a_r) = make_pair("alpha");
    let (b_l, b_r) = make_pair("beta");

    let mut h = TabBarHarness::with_first_tab(
        LaunchTarget::Files {
            paths: vec![a_l.clone(), a_r.clone()],
            labels: Vec::new(),
            output: None,
        },
        1,
        TabBarPosition::Top,
    );
    h.app.open_target_with_activation(
        &h.ctx,
        LaunchTarget::Files {
            paths: vec![b_l.clone(), b_r.clone()],
            labels: Vec::new(),
            output: None,
        },
        PrefetchedTargetWork::None,
        false,
    );
    h.app.push_launcher_tab_with_activation(false); // index 2 (blank launcher)
    h.app.push_launcher_tab_with_activation(false); // index 3 (blank launcher)

    // Wait for alpha FileDiff to load, then type an unsaved edit so we verify
    // discarding & closing still restores a clean title without a leading `*`.
    for _ in 0..200 {
        h.frame(vec![]);
        if matches!(&h.app.tabs[0].kind, Tab::FileDiff(t) if !t.is_loading()) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    h.frame(vec![egui::Event::Text("unsaved ".into())]);
    assert!(h.app.tabs[0].kind.has_unsaved());

    // Initially there are no closed tabs: context menu item is disabled and Shift+Ctrl+T is a no-op.
    let ids_before = h.ids();
    let out = h.right_click(h.tab_rect(ids_before[0]).center());
    let restore_pos = find_label_center(&out.shapes, "Restore closed tab")
        .expect("tab context menu should include Restore closed tab");
    h.click(restore_pos);
    assert_eq!(h.ids(), ids_before);
    h.frame(vec![key_press_event(
        Key::T,
        Modifiers::COMMAND.plus(Modifiers::SHIFT),
    )]);
    assert_eq!(h.ids(), ids_before);

    // Close a blank launcher tab (index 3): must not be added to closed-tab history.
    h.app.force_close_tab(&h.ctx, 3);
    assert!(h.app.closed_tabs.is_empty());

    // Close beta (index 1), then force-close dirty alpha (index 0).
    let beta_title = h.app.tabs[1].kind.title();
    let alpha_clean_title = h.app.tabs[0].kind.title().trim_start_matches('*').to_owned();
    let launcher_id = h.app.tabs[2].id;
    h.app.force_close_tab(&h.ctx, 1);
    h.app.force_close_tab(&h.ctx, 0);
    assert_eq!(h.ids(), vec![launcher_id]);
    assert_eq!(h.app.closed_tabs.len(), 2);

    // 1. Shift+Ctrl+T restores the most recently closed tab (alpha) at index 0.
    h.frame(vec![key_press_event(
        Key::T,
        Modifiers::COMMAND.plus(Modifiers::SHIFT),
    )]);
    assert_eq!(h.app.tabs.len(), 2);
    assert_eq!(h.app.active, 0);
    assert_eq!(h.app.tabs[0].kind.title(), alpha_clean_title);
    assert!(!h.app.tabs[0].kind.has_unsaved());
    assert_eq!(h.app.tabs[1].id, launcher_id);
    if let Tab::FileDiff(tab) = &h.app.tabs[0].kind {
        assert_eq!(tab.pane_paths(), vec![a_l, a_r]);
    } else {
        panic!("expected restored FileDiff tab");
    }

    // 2. Context menu "Restore closed tab" restores beta at index 1 (between alpha and launcher).
    let out = h.right_click(h.tab_rect(h.app.tabs[0].id).center());
    let restore_pos = find_label_center(&out.shapes, "Restore closed tab")
        .expect("context menu should show enabled Restore closed tab");
    h.click(restore_pos);
    assert_eq!(h.app.tabs.len(), 3);
    assert_eq!(h.app.active, 1);
    assert_eq!(h.app.tabs[0].kind.title(), alpha_clean_title);
    assert_eq!(h.app.tabs[1].kind.title(), beta_title);
    assert_eq!(h.app.tabs[2].id, launcher_id);
    if let Tab::FileDiff(tab) = &h.app.tabs[1].kind {
        assert_eq!(tab.pane_paths(), vec![b_l, b_r]);
    } else {
        panic!("expected restored FileDiff tab");
    }
    assert!(h.app.closed_tabs.is_empty());
}

#[test]
fn restore_closed_tab_adjusts_for_removals_insertions_reorders_and_detached_close() {
    let dir = tempfile::tempdir().unwrap();
    let make_target = |name: &str| {
        let l = dir.path().join(format!("{name}_l.txt"));
        let r = dir.path().join(format!("{name}_r.txt"));
        std::fs::write(&l, format!("{name} l\n")).unwrap();
        std::fs::write(&r, format!("{name} r\n")).unwrap();
        LaunchTarget::Files {
            paths: vec![l, r],
            labels: vec![name.into(), format!("{name}2")],
            output: None,
        }
    };

    let mut h = ImmediateViewportHarness::new(make_target("t0"), 1, false);
    for name in ["t1", "t2", "t3", "t4"] {
        h.app
            .open_target_with_activation(&h.ctx, make_target(name), PrefetchedTargetWork::None, false);
    }
    let titles = |h: &ImmediateViewportHarness| -> Vec<String> {
        h.app.tabs.iter().map(|t| t.kind.title()).collect()
    };

    // Initial: [t0, t1, t2, t3, t4]
    h.app.force_close_tab(&h.ctx, 1); // close t1 -> [t0, t2, t3, t4]
    h.app.detach_tab(&h.ctx, 1); // detach t2 -> [t0, t3, t4]
    let vp_t2 = h.app.detached[0].viewport_id;
    h.app.force_close_tab(&h.ctx, 1); // close t3 -> [t0, t4]
    h.app.open_target_with_activation(
        &h.ctx,
        make_target("t5"),
        PrefetchedTargetWork::None,
        false,
    ); // [t0, t4, t5]
    // Move t5 before t0 -> order becomes [t5, t0, (t1), (t2), (t3), t4]
    h.app.move_tab(2, 0);
    assert_eq!(titles(&h), vec!["t5 | t52", "t0 | t02", "t4 | t42"]);

    // Restore t3 (LIFO) -> between t0 and t4
    assert!(h.app.restore_closed_tab(&h.ctx, true));
    assert_eq!(
        titles(&h),
        vec!["t5 | t52", "t0 | t02", "t3 | t32", "t4 | t42"]
    );
    assert_eq!(h.app.active, 2);

    // Reattach t2 -> between t0 and t3
    h.frame(vec![]);
    h.state.borrow_mut().pending_close.insert(vp_t2);
    h.frame(vec![]);
    assert_eq!(
        titles(&h),
        vec!["t5 | t52", "t0 | t02", "t2 | t22", "t3 | t32", "t4 | t42"]
    );
    assert_eq!(h.app.active, 2);

    // Restore t1 -> between t0 and t2
    assert!(h.app.restore_closed_tab(&h.ctx, true));
    assert_eq!(
        titles(&h),
        vec![
            "t5 | t52",
            "t0 | t02",
            "t1 | t12",
            "t2 | t22",
            "t3 | t32",
            "t4 | t42",
        ]
    );
    assert_eq!(h.app.active, 2);

    // Detach t2 and close it inside the detached window via Ctrl+W; Shift+Ctrl+T
    // must restore it back to index 3 in the main window.
    h.app.detach_tab(&h.ctx, 3);
    let vp_t2_close = h.app.detached[0].viewport_id;
    h.frame(vec![]);
    h.queue_child_events(vp_t2_close, vec![key_press_event(Key::W, Modifiers::COMMAND)]);
    h.frame(vec![]);
    assert!(h.app.detached.is_empty());
    assert_eq!(h.app.tabs.len(), 5);
    assert_eq!(h.app.closed_tabs.len(), 1);

    h.frame(vec![key_press_event(
        Key::T,
        Modifiers::COMMAND.plus(Modifiers::SHIFT),
    )]);
    assert_eq!(
        titles(&h),
        vec![
            "t5 | t52",
            "t0 | t02",
            "t1 | t12",
            "t2 | t22",
            "t3 | t32",
            "t4 | t42",
        ]
    );
    assert_eq!(h.app.active, 3);
}

#[test]
fn restore_closed_tab_supports_dir_git_vcs_git_log_deferred_and_repo_top_tabs() {
    let dir = tempfile::tempdir().unwrap();
    let left_dir = dir.path().join("left");
    let right_dir = dir.path().join("right");
    std::fs::create_dir_all(&left_dir).unwrap();
    std::fs::create_dir_all(&right_dir).unwrap();
    let left_file = left_dir.join("x.txt");
    let right_file = right_dir.join("x.txt");
    std::fs::write(&left_file, "a\n").unwrap();
    std::fs::write(&right_file, "b\n").unwrap();

    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let repo_ws = dir.path().join("ws");
    std::fs::create_dir_all(&repo_ws).unwrap();

    let ctx = egui::Context::default();
    let mut app = ContraApp::new(&ctx, LaunchTarget::Empty, test_loaded_settings(), 1.0);

    // 1. DirDiff
    app.open_target_with_activation(
        &ctx,
        LaunchTarget::Dirs {
            left: left_dir.clone(),
            right: right_dir.clone(),
        },
        PrefetchedTargetWork::None,
        false,
    );
    // 2. DeferredFileDiff
    app.open_dir_action_with_activation(
        &ctx,
        DirOpenAction {
            rel_path: std::path::PathBuf::from("x.txt"),
            left: Some(left_file.clone()),
            right: Some(right_file.clone()),
            left_root: Some(left_dir.clone()),
            right_root: Some(right_dir.clone()),
        },
        false,
    );
    // 3. GitVcs (custom title via RepoTopOpenAction::LocalDiff)
    app.open_repo_top_action(
        &ctx,
        RepoTopOpenAction::LocalDiff {
            rel_path: std::path::PathBuf::from("frameworks/base"),
            repo_root: repo.clone(),
        },
        false,
    );
    // 4. GitLog (with subdir)
    app.open_target_with_activation(
        &ctx,
        LaunchTarget::GitLog {
            repo_root: repo.clone(),
            subdir: Some(std::path::PathBuf::from("sub")),
        },
        PrefetchedTargetWork::None,
        false,
    );
    // 5. DeferredGitLog
    app.open_repo_top_action(
        &ctx,
        RepoTopOpenAction::GitLog {
            rel_path: std::path::PathBuf::from("packages/apps"),
            repo_root: repo.clone(),
            background: true,
        },
        true,
    );
    // 6. RepoTop
    app.open_target_with_activation(
        &ctx,
        LaunchTarget::RepoTop {
            repo_top: repo_ws.clone(),
        },
        PrefetchedTargetWork::None,
        false,
    );
    assert_eq!(app.tabs.len(), 7);

    // Close indices 1..=6 in forward order (always index 1).
    for _ in 0..6 {
        app.force_close_tab(&ctx, 1);
    }
    assert_eq!(app.tabs.len(), 1);
    assert_eq!(app.closed_tabs.len(), 6);

    // Restore in LIFO order: RepoTop, DeferredGitLog (materialized), GitLog, GitVcs,
    // DeferredFileDiff (materialized), DirDiff.
    assert!(app.restore_closed_tab(&ctx, true));
    assert!(matches!(&app.tabs[1].kind, Tab::RepoTop(t) if t.repo_top() == repo_ws));

    assert!(app.restore_closed_tab(&ctx, true));
    assert!(
        matches!(&app.tabs[1].kind, Tab::GitLog(t) if t.title() == "log: packages/apps" && t.repo_root() == repo)
    );

    assert!(app.restore_closed_tab(&ctx, true));
    assert!(
        matches!(&app.tabs[1].kind, Tab::GitLog(t) if t.repo_root() == repo && t.subdir() == Some(std::path::Path::new("sub")))
    );

    assert!(app.restore_closed_tab(&ctx, true));
    assert!(
        matches!(&app.tabs[1].kind, Tab::GitVcs(t) if t.title() == "git: frameworks/base" && t.repo_root() == repo)
    );

    assert!(app.restore_closed_tab(&ctx, true));
    assert!(matches!(&app.tabs[1].kind, Tab::FileDiff(t) if t.pane_paths() == vec![left_file.clone(), right_file.clone()]));

    assert!(app.restore_closed_tab(&ctx, true));
    assert!(matches!(&app.tabs[1].kind, Tab::DirDiff(t) if t.roots() == (left_dir.as_path(), right_dir.as_path())));

    assert_eq!(app.tabs.len(), 7);
    assert!(app.closed_tabs.is_empty());
}

#[test]
fn restore_closed_tab_caps_history_and_evicts_oldest_from_tab_order() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a.txt");
    let b = dir.path().join("b.txt");
    std::fs::write(&a, "a\n").unwrap();
    std::fs::write(&b, "b\n").unwrap();

    let ctx = egui::Context::default();
    let mut app = ContraApp::new(&ctx, LaunchTarget::Empty, test_loaded_settings(), 1.0);
    let total = MAX_CLOSED_TABS + 5;
    for i in 0..total {
        app.open_target_with_activation(
            &ctx,
            LaunchTarget::Files {
                paths: vec![a.clone(), b.clone()],
                labels: vec![format!("tab_{i}"), "r".into()],
                output: None,
            },
            PrefetchedTargetWork::None,
            false,
        );
        app.force_close_tab(&ctx, 1);
    }

    assert_eq!(app.closed_tabs.len(), MAX_CLOSED_TABS);
    app.debug_assert_tab_order_invariant();

    // The most recent MAX_CLOSED_TABS tabs are restored; the oldest 5 were evicted.
    for expected in (5..total).rev() {
        assert!(app.restore_closed_tab(&ctx, true));
        assert_eq!(app.tabs[app.active].kind.title(), format!("tab_{expected} | r"));
    }
    assert!(!app.restore_closed_tab(&ctx, true));
    assert_eq!(app.tabs.len(), 1 + MAX_CLOSED_TABS);
}

#[test]
fn restore_closed_tab_from_detached_window_respects_main_modal_and_noop_focus() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a.txt");
    let b = dir.path().join("b.txt");
    std::fs::write(&a, "left\n").unwrap();
    std::fs::write(&b, "right\n").unwrap();
    let file_target = LaunchTarget::Files {
        paths: vec![a, b],
        labels: vec!["restored".into(), "r".into()],
        output: None,
    };

    let mut h = ImmediateViewportHarness::new(file_target, 3, false);
    // Tabs: [FileDiff(0), Launcher1(1), Launcher2(2)]
    h.app.detach_tab(&h.ctx, 2);
    let vp_detached = h.app.detached[0].viewport_id;
    h.frame(vec![]);

    // Shift+Ctrl+T in detached window when no closed tabs exist must not steal focus.
    h.queue_child_events(
        vp_detached,
        vec![key_press_event(
            Key::T,
            Modifiers::COMMAND.plus(Modifiers::SHIFT),
        )],
    );
    let noop_out = h.frame(vec![]);
    assert!(
        !noop_out.viewport_output[&egui::ViewportId::ROOT]
            .commands
            .contains(&egui::ViewportCommand::Focus),
        "no-op Shift+Ctrl+T in detached window must not focus main window"
    );

    // Close FileDiff at index 0, open a modal on the remaining Launcher1 (now index 0),
    // and press Shift+Ctrl+T in the detached window: restores at index 0 while shifting
    // active to 1 so the modal tab stays active.
    let modal_tab_id = h.app.tabs[1].id;
    h.app.force_close_tab(&h.ctx, 0);
    h.app.pending_close_id = Some(modal_tab_id);
    assert_eq!(h.app.active, 0);
    h.frame(vec![]);

    h.queue_child_events(
        vp_detached,
        vec![key_press_event(
            Key::T,
            Modifiers::COMMAND.plus(Modifiers::SHIFT),
        )],
    );
    let restore_out = h.frame(vec![]);
    assert!(
        restore_out.viewport_output[&egui::ViewportId::ROOT]
            .commands
            .contains(&egui::ViewportCommand::Focus),
        "restoring a tab from a detached window should focus the main window"
    );
    assert_eq!(h.app.tabs.len(), 2);
    assert_eq!(h.app.tabs[0].kind.title(), "restored | r");
    assert_eq!(h.app.tabs[1].id, modal_tab_id);
    assert_eq!(h.app.active, 1, "active modal tab must not be displaced");
}

#[test]
fn restore_closed_tab_preserves_absent_dir_pane_and_restores_replaced_last_main_tab() {
    let dir = tempfile::tempdir().unwrap();
    let left_dir = dir.path().join("left");
    let right_dir = dir.path().join("right");
    std::fs::create_dir_all(&left_dir).unwrap();
    std::fs::create_dir_all(&right_dir).unwrap();
    let right_only = right_dir.join("only_right.txt");
    std::fs::write(&right_only, "hello\n").unwrap();

    // 1. Closing a DirDiff file tab with an absent left side and restoring it keeps
    // the left pane absent (unbound) and reloads the right file.
    let ctx = egui::Context::default();
    let mut app = ContraApp::new(&ctx, LaunchTarget::Empty, test_loaded_settings(), 1.0);
    app.open_dir_action(
        &ctx,
        DirOpenAction {
            rel_path: std::path::PathBuf::from("only_right.txt"),
            left: None,
            right: Some(right_only.clone()),
            left_root: Some(left_dir),
            right_root: Some(right_dir),
        },
    );
    app.force_close_tab(&ctx, 1);
    assert!(app.restore_closed_tab(&ctx, true));
    if let Tab::FileDiff(tab) = &app.tabs[1].kind {
        assert_eq!(tab.pane_paths(), vec![right_only.clone()]);
        assert_eq!(tab.title(), "only_right.txt");
    } else {
        panic!("expected restored FileDiff tab");
    }

    // 2. Closing the last non-launcher tab in the main window while a detached window
    // is open replaces it with a blank launcher; restoring places the closed diff back
    // at index 0 ahead of the blank launcher.
    let a = dir.path().join("a.txt");
    let b = dir.path().join("b.txt");
    std::fs::write(&a, "one\n").unwrap();
    std::fs::write(&b, "two\n").unwrap();
    let mut h = ImmediateViewportHarness::new(
        LaunchTarget::Files {
            paths: vec![a, b],
            labels: vec!["main_diff".into(), "r".into()],
            output: None,
        },
        2,
        false,
    );
    h.app.detach_tab(&h.ctx, 1);
    h.frame(vec![key_press_event(Key::W, Modifiers::COMMAND)]);
    assert_eq!(h.app.tabs.len(), 1);
    assert!(matches!(h.app.tabs[0].kind, Tab::Launcher(_)));
    let replacement_launcher_id = h.app.tabs[0].id;

    h.frame(vec![key_press_event(
        Key::T,
        Modifiers::COMMAND.plus(Modifiers::SHIFT),
    )]);
    assert_eq!(h.app.tabs.len(), 2);
    assert_eq!(h.app.active, 0);
    assert_eq!(h.app.tabs[0].kind.title(), "main_diff | r");
    assert_eq!(h.app.tabs[1].id, replacement_launcher_id);
}

#[test]
fn repeat_sensitive_shortcuts_drain_multiple_presses_per_frame() {
    let ctx = egui::Context::default();
    let mut app = ContraApp::new(&ctx, LaunchTarget::Empty, test_loaded_settings(), 1.0);
    for _ in 0..3 {
        app.push_launcher_tab();
    }
    app.active = 0;

    let _ = ctx.run(
        egui::RawInput {
            events: vec![
                key_press_event(Key::Equals, Modifiers::COMMAND),
                key_press_event(Key::Equals, Modifiers::COMMAND),
            ],
            ..Default::default()
        },
        |ctx| app.handle_zoom_shortcuts(ctx),
    );
    assert!((app.settings.ui_zoom - 1.2).abs() < 1e-6);

    let _ = ctx.run(
        egui::RawInput {
            events: vec![
                key_press_event(Key::Minus, Modifiers::COMMAND),
                key_press_event(Key::Equals, Modifiers::COMMAND),
                key_press_event(Key::Minus, Modifiers::COMMAND),
            ],
            ..Default::default()
        },
        |ctx| app.handle_zoom_shortcuts(ctx),
    );
    assert!((app.settings.ui_zoom - 1.1).abs() < 1e-6);

    let ids: Vec<u64> = app.tabs.iter().map(|t| t.id).collect();
    let _ = ctx.run(
        egui::RawInput {
            events: vec![
                key_press_event(Key::PageDown, Modifiers::COMMAND),
                key_press_event(Key::PageDown, Modifiers::COMMAND),
            ],
            ..Default::default()
        },
        |ctx| {
            app.handle_window_shortcuts(ctx);
        },
    );
    assert_eq!(app.active, 2);

    let cmd_shift = Modifiers::COMMAND.plus(Modifiers::SHIFT);
    let _ = ctx.run(
        egui::RawInput {
            events: vec![
                key_press_event(Key::PageUp, cmd_shift),
                key_press_event(Key::PageUp, cmd_shift),
            ],
            ..Default::default()
        },
        |ctx| {
            app.handle_window_shortcuts(ctx);
        },
    );
    assert_eq!(app.active, 0);
    assert_eq!(
        app.tabs.iter().map(|t| t.id).collect::<Vec<_>>(),
        vec![ids[2], ids[0], ids[1], ids[3]]
    );
}

#[test]
fn apply_tab_frame_actions_requests_repaint_when_window_title_is_unchanged() {
    let ctx = egui::Context::default();
    let repaints = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = Arc::clone(&repaints);
    ctx.set_request_repaint_callback(move |_| {
        counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    });

    let mut app = ContraApp::new(&ctx, LaunchTarget::Empty, test_loaded_settings(), 1.0);
    let title_before = app.active_window_title().to_owned();
    let first_id = app.tabs[0].id;

    // Empty actions do not trigger an extra repaint.
    let before = repaints.load(std::sync::atomic::Ordering::SeqCst);
    app.apply_tab_frame_actions(&ctx, TabFrameActions::default(), true);
    assert_eq!(repaints.load(std::sync::atomic::Ordering::SeqCst), before);

    // Launching from the main window's launcher tab appends a new active tab while
    // keeping the launcher tab open, and still schedules a repaint when window_title
    // stays unchanged.
    let before = repaints.load(std::sync::atomic::Ordering::SeqCst);
    app.apply_tab_frame_actions(
        &ctx,
        TabFrameActions {
            launched: Some(LaunchTarget::Empty),
            ..Default::default()
        },
        true,
    );
    assert_eq!(app.tabs.len(), 2);
    assert_eq!(app.active, 1);
    assert_eq!(app.tabs[0].id, first_id);
    assert_ne!(app.tabs[1].id, first_id);
    assert_eq!(app.active_window_title(), title_before);
    assert!(repaints.load(std::sync::atomic::Ordering::SeqCst) > before);

    // Drain egui's pending immediate repaint so the next `request_repaint` fires the
    // callback instead of being coalesced with the already-queued `Duration::ZERO` delay.
    let mut settled = false;
    for _ in 0..4 {
        let out = ctx.run(egui::RawInput::default(), |_| {});
        if !out.viewport_output[&egui::ViewportId::ROOT]
            .repaint_delay
            .is_zero()
        {
            settled = true;
            break;
        }
    }
    assert!(settled);

    // Appending a foreground tab from a detached window with the same window title
    // also schedules a repaint.
    let before = repaints.load(std::sync::atomic::Ordering::SeqCst);
    app.apply_tab_frame_actions(
        &ctx,
        TabFrameActions {
            launched: Some(LaunchTarget::Empty),
            ..Default::default()
        },
        false,
    );
    assert_eq!(app.tabs.len(), 3);
    assert_eq!(app.active, 2);
    assert_eq!(app.active_window_title(), title_before);
    assert!(repaints.load(std::sync::atomic::Ordering::SeqCst) > before);
}

#[test]
fn launcher_enter_respects_focus_and_modifiers() {
    let dir = tempfile::tempdir().unwrap();
    let f1 = dir.path().join("a.txt");
    let f2 = dir.path().join("b.txt");
    std::fs::write(&f1, "a\n").unwrap();
    std::fs::write(&f2, "b\n").unwrap();

    let ctx = egui::Context::default();
    let mut state = LauncherState {
        mode: LauncherMode::TwoWayFile,
        path_a: f1.display().to_string(),
        path_b: f2.display().to_string(),
        ..LauncherState::default()
    };
    let mut other_id = None;
    let run_with_chrome = |ctx: &egui::Context,
                           state: &mut LauncherState,
                           events: Vec<egui::Event>,
                           other_id: &mut Option<egui::Id>| {
        let mut other_clicked = false;
        let mut submitted = None;
        let _ = ctx.run(
            egui::RawInput {
                events,
                ..Default::default()
            },
            |ctx| {
                egui::TopBottomPanel::top("launcher_test_chrome").show(ctx, |ui| {
                    let resp = ui.button("Other");
                    *other_id = Some(resp.id);
                    other_clicked = resp.clicked();
                });
                egui::CentralPanel::default().show(ctx, |ui| {
                    let mut recent = Vec::new();
                    submitted = show_launcher(ui, state, &mut recent, true);
                });
            },
        );
        (other_clicked, submitted)
    };

    let _ = run_with_chrome(&ctx, &mut state, vec![], &mut other_id);
    let btn_id = other_id.expect("chrome button should render");

    // Focused unrelated button + Enter activates the button without submitting.
    ctx.memory_mut(|m| m.request_focus(btn_id));
    let (other_clicked, submitted) = run_with_chrome(
        &ctx,
        &mut state,
        vec![key_press_event(Key::Enter, Modifiers::NONE)],
        &mut other_id,
    );
    assert!(other_clicked);
    assert!(submitted.is_none());

    // Ctrl+Enter does not submit even with no focused widget.
    ctx.memory_mut(|m| m.surrender_focus(btn_id));
    let (_, submitted) = run_with_chrome(
        &ctx,
        &mut state,
        vec![key_press_event(Key::Enter, Modifiers::COMMAND)],
        &mut other_id,
    );
    assert!(submitted.is_none());

    // Bare Enter with no focus submits.
    let (_, submitted) = run_with_chrome(
        &ctx,
        &mut state,
        vec![key_press_event(Key::Enter, Modifiers::NONE)],
        &mut other_id,
    );
    assert!(submitted.is_some());

    // Focused launcher TextEdit rejects Ctrl+Enter and submits on bare Enter.
    let input_ctx = egui::Context::default();
    let run_plain = |state: &mut LauncherState, events: Vec<egui::Event>| {
        let mut submitted = None;
        let _ = input_ctx.run(
            egui::RawInput {
                events,
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let mut recent = Vec::new();
                    submitted = show_launcher(ui, state, &mut recent, true);
                });
            },
        );
        submitted
    };
    assert!(run_plain(&mut state, vec![]).is_none());
    // Tab past the five mode buttons into the first path TextEdit.
    for _ in 0..6 {
        assert!(run_plain(&mut state, vec![key_press_event(Key::Tab, Modifiers::NONE)]).is_none());
    }
    let focused_input = input_ctx.memory(|m| m.focused());
    assert!(focused_input.is_some());
    assert!(run_plain(
        &mut state,
        vec![key_press_event(Key::Enter, Modifiers::COMMAND)]
    )
    .is_none());
    assert_eq!(input_ctx.memory(|m| m.focused()), focused_input);
    assert!(run_plain(
        &mut state,
        vec![key_press_event(Key::Enter, Modifiers::NONE)]
    )
    .is_some());
}

#[test]
fn sync_font_slot_loads_async_discards_stale_and_clears_sync() {
    let dir = tempfile::tempdir().unwrap();
    let missing_path = dir.path().join("missing.ttf");

    let ctx = egui::Context::default();
    let mut app = ContraApp::new(&ctx, LaunchTarget::Empty, test_loaded_settings(), 1.0);
    app.font_catalog = FontCatalogState::from_catalog(crate::fonts::FontCatalog {
        monospace: vec![crate::fonts::SystemFont {
            family: "MissingMono".into(),
            path: missing_path,
            index: 0,
        }],
        all: Vec::new(),
    });

    *app.settings.font_family_mut(FontSlot::Editor) = Some("MissingMono".into());
    app.sync_font_slot(&ctx, FontSlot::Editor, &None);
    assert!(app.settings_dialog.font_error(FontSlot::Editor).is_none());

    let deadline = Instant::now() + Duration::from_secs(2);
    while app.settings_dialog.font_error(FontSlot::Editor).is_none() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for async font slot error"
        );
        app.poll_font_slot_loads(&ctx);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(*app.settings.font_family(FontSlot::Editor), None);

    // Stale completion with an older request_id is ignored while the current
    // request installs cleanly and clearing to None applies synchronously.
    let idx = FontSlot::Editor.index();
    let req_id = app.font_slot_req_ids[idx].wrapping_add(1);
    app.font_slot_req_ids[idx] = req_id;
    *app.settings.font_family_mut(FontSlot::Editor) = Some("GoodMono".into());
    app.font_slot_pending_prev[idx] = Some(None);
    let gen_before = app.font_generation;

    app.font_slot_tx
        .send(FontSlotLoadResult {
            slot: FontSlot::Editor,
            request_id: req_id - 1,
            family: Some("GoodMono".into()),
            result: Err("stale error".into()),
        })
        .unwrap();
    app.poll_font_slot_loads(&ctx);
    assert_ne!(
        app.settings_dialog.font_error(FontSlot::Editor),
        Some("stale error")
    );
    assert_eq!(
        app.settings.font_family(FontSlot::Editor).as_deref(),
        Some("GoodMono")
    );
    assert_eq!(app.font_generation, gen_before);

    app.font_slot_tx
        .send(FontSlotLoadResult {
            slot: FontSlot::Editor,
            request_id: req_id,
            family: Some("GoodMono".into()),
            result: Ok(Some(bundled_test_face())),
        })
        .unwrap();
    app.poll_font_slot_loads(&ctx);
    assert_eq!(app.font_generation, gen_before.wrapping_add(1));
    assert!(app.settings_dialog.font_error(FontSlot::Editor).is_none());

    *app.settings.font_family_mut(FontSlot::Editor) = None;
    app.sync_font_slot(&ctx, FontSlot::Editor, &Some("GoodMono".into()));
    assert_eq!(app.font_generation, gen_before.wrapping_add(2));
}

#[test]
fn startup_font_wait_timeout_unblocks_rendering_and_applies_late_slots() {
    let ctx = egui::Context::default();
    let mut settings = test_loaded_settings();
    *settings.settings.font_family_mut(FontSlot::Editor) = Some("CustomMono".into());

    let (tx, rx) = std::sync::mpsc::channel();
    let mut prefetch = StartupPrefetch::empty();
    prefetch.fonts = Some(rx);
    let mut app = ContraApp::new_with_prefetch(&ctx, LaunchTarget::Empty, settings, 1.0, prefetch);
    assert!(app.is_waiting_for_startup_fonts());

    let out0 = ctx.run(egui::RawInput::default(), |ctx| app.update_ui(ctx));
    assert!(!shapes_contain_text(&out0.shapes));
    let delay = out0
        .viewport_output
        .get(&egui::ViewportId::ROOT)
        .map(|vp| vp.repaint_delay)
        .expect("root viewport output should be present");
    assert!(delay <= STARTUP_FONT_WAIT_TIMEOUT);

    app.startup_font_wait_started = Instant::now()
        .checked_sub(STARTUP_FONT_WAIT_TIMEOUT)
        .expect("monotonic clock should exceed startup font wait timeout");
    let out1 = ctx.run(egui::RawInput::default(), |ctx| app.update_ui(ctx));
    assert!(!app.awaiting_startup_fonts);
    assert!(!app.is_waiting_for_startup_fonts());
    assert!(shapes_contain_text(&out1.shapes));

    // Slots arriving after the fallback deadline still install cleanly without
    // re-entering the blank loading hold.
    let gen_before = app.font_generation;
    tx.send(crate::fonts::StartupFontEvent::Slots([
        Some(("CustomMono".into(), Ok(bundled_test_face()))),
        None,
        None,
    ]))
    .unwrap();
    let out2 = ctx.run(egui::RawInput::default(), |ctx| app.update_ui(ctx));
    assert_eq!(app.font_generation, gen_before.wrapping_add(1));
    assert!(!app.pending_font_apply);
    assert!(shapes_contain_text(&out2.shapes));
}

#[test]
fn prefs_persist_is_debounced_and_flushed_on_exit() {
    use eframe::App as _;

    let ctx = egui::Context::default();
    let mut app = ContraApp::new(&ctx, LaunchTarget::Empty, test_loaded_settings(), 1.0);
    // Let initial layout frames settle before marking prefs dirty.
    let _ = ctx.run(egui::RawInput::default(), |ctx| app.update_ui(ctx));
    let _ = ctx.run(egui::RawInput::default(), |ctx| app.update_ui(ctx));

    app.prefs_dirty = true;
    let out = ctx.run(egui::RawInput::default(), |ctx| app.update_ui(ctx));
    assert!(app.prefs_dirty);
    assert!(app.prefs_persist_at.is_some());
    let delay = out
        .viewport_output
        .get(&egui::ViewportId::ROOT)
        .map(|vp| vp.repaint_delay)
        .expect("root viewport output should be present");
    assert!(delay <= PERSIST_DEBOUNCE);

    app.prefs_persist_at = Some(
        Instant::now()
            .checked_sub(Duration::from_millis(1))
            .expect("monotonic clock should exceed 1ms"),
    );
    let _ = ctx.run(egui::RawInput::default(), |ctx| app.update_ui(ctx));
    assert!(!app.prefs_dirty);
    assert!(app.prefs_persist_at.is_none());

    // `on_exit` flushes immediately without waiting for the debounce deadline.
    app.prefs_dirty = true;
    let _ = ctx.run(egui::RawInput::default(), |ctx| app.update_ui(ctx));
    assert!(app.prefs_dirty);
    assert!(app.prefs_persist_at.is_some());
    app.on_exit(None);
    assert!(!app.prefs_dirty);
    assert!(app.prefs_persist_at.is_none());
}

#[test]
fn keyboard_move_tab_tracks_index_and_scrolls_active_tab_into_view() {
    let mut h = TabBarHarness::new(25, TabBarPosition::Top);
    let moved_id = h.ids()[0];
    assert_eq!(
        h.app.last_tab_bar_state,
        Some((moved_id, 0, TabBarPosition::Top))
    );

    let cmd_shift = Modifiers::COMMAND.plus(Modifiers::SHIFT);
    h.frame(vec![key_press_event(Key::PageDown, cmd_shift); 15]);
    assert_eq!(h.app.active, 15);
    assert_eq!(h.app.tabs[15].id, moved_id);
    for _ in 0..10 {
        h.frame(vec![]);
    }
    assert_eq!(
        h.app.last_tab_bar_state,
        Some((moved_id, 15, TabBarPosition::Top))
    );
    let rect = h.tab_rect(moved_id);
    assert!(
        rect.right() > 0.0 && rect.left() < h.size.x,
        "moved active tab should be scrolled into view, got {rect:?}"
    );
}

#[test]
fn custom_titlebar_icon_keyboard_activation_toggles_system_menu() {
    let ctx = egui::Context::default();
    let mut app = ContraApp::new(&ctx, LaunchTarget::Empty, test_loaded_settings(), 1.0)
        .with_custom_titlebar(true);
    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0));
    let run = |app: &mut ContraApp, events: Vec<egui::Event>| {
        ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                events,
                focused: true,
                ..Default::default()
            },
            |ctx| app.update_ui(ctx),
        )
    };
    let _ = run(&mut app, vec![]);
    let icon_id = egui::Id::new(MAIN_TITLEBAR_SCOPE_ID).with("icon");

    for key in [Key::Enter, Key::Space] {
        ctx.memory_mut(|m| m.request_focus(icon_id));
        let open_out = run(&mut app, vec![key_press_event(key, Modifiers::NONE)]);
        assert!(app.is_system_menu_open(&ctx), "{key:?} should open menu");
        assert!(!root_viewport_cmds(&open_out).contains(&egui::ViewportCommand::Minimized(true)));

        ctx.memory_mut(|m| m.request_focus(icon_id));
        let close_out = run(&mut app, vec![key_press_event(key, Modifiers::NONE)]);
        assert!(!app.is_system_menu_open(&ctx), "{key:?} should close menu");
        assert!(!root_viewport_cmds(&close_out).contains(&egui::ViewportCommand::Minimized(true)));
    }
}

#[test]
fn window_resize_border_suppresses_primary_press_for_downstream_widgets() {
    let ctx = egui::Context::default();
    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0));
    let scope_id = egui::Id::new("resize_border_suppress_test");
    let edge_pos = egui::pos2(2.0, 200.0);

    let run = |time: f64, events: Vec<egui::Event>| {
        let mut started = false;
        let mut primary_pressed_in_panel = false;
        let mut clicked = false;
        let mut dragged = false;
        let out = ctx.run(
            egui::RawInput {
                time: Some(time),
                screen_rect: Some(screen),
                events,
                ..Default::default()
            },
            |ctx| {
                started = render_window_resize_borders(
                    ctx,
                    scope_id,
                    false,
                    false,
                    false,
                    TitlebarControlRects::default(),
                )
                .started;
                CentralPanel::default()
                    .frame(egui::Frame::NONE)
                    .show(ctx, |ui| {
                        primary_pressed_in_panel = ui.input(|i| i.pointer.primary_pressed());
                        let resp =
                            ui.allocate_response(ui.available_size(), egui::Sense::click_and_drag());
                        clicked = resp.clicked();
                        dragged = resp.dragged();
                    });
            },
        );
        (out, started, primary_pressed_in_panel, clicked, dragged)
    };

    let _ = run(1.0, vec![egui::Event::PointerMoved(edge_pos)]);
    let (press_out, started, primary_pressed_in_panel, clicked, dragged) = run(
        1.05,
        vec![
            egui::Event::PointerMoved(edge_pos),
            egui::Event::PointerButton {
                pos: edge_pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: Modifiers::NONE,
            },
        ],
    );
    assert!(started);
    assert!(root_viewport_cmds(&press_out)
        .contains(&egui::ViewportCommand::BeginResize(
            egui::viewport::ResizeDirection::West
        )));
    assert!(!primary_pressed_in_panel);
    assert!(!clicked);
    assert!(!dragged);

    let (_, release_started, _, release_clicked, release_dragged) = run(
        1.10,
        vec![egui::Event::PointerButton {
            pos: edge_pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: Modifiers::NONE,
        }],
    );
    assert!(!release_started);
    assert!(!release_clicked);
    assert!(!release_dragged);
}

#[test]
fn intercept_border_resize_preserves_prior_primary_events_in_same_frame() {
    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0));
    let inside = egui::pos2(400.0, 300.0);
    let edge = egui::pos2(2.0, 300.0);
    let mut raw = egui::RawInput {
        screen_rect: Some(screen),
        events: vec![
            egui::Event::PointerButton {
                pos: inside,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: Modifiers::NONE,
            },
            egui::Event::PointerButton {
                pos: edge,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: Modifiers::NONE,
            },
            egui::Event::PointerButton {
                pos: edge,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: Modifiers::NONE,
            },
        ],
        ..Default::default()
    };
    let dir = intercept_border_resize_raw_input(
        30.0,
        &mut raw,
        screen,
        0,
        false,
        false,
        false,
        |_| false,
    );
    assert!(dir.is_some());
    assert_eq!(raw.events.len(), 1);
    assert!(matches!(
        raw.events[0],
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            ..
        } if pos == inside
    ));
}

#[test]
#[should_panic(expected = "load_failed")]
fn contra_app_new_rejects_writable_settings_in_tests() {
    let ctx = egui::Context::default();
    let loaded = LoadedSettings {
        settings: Settings::default(),
        load_failed: false,
    };
    let _ = ContraApp::new(&ctx, LaunchTarget::Empty, loaded, 1.0);
}

#[test]
fn top_level_git_and_repo_opens_record_recent_dirs_without_subproject_or_file_pollution() {
    let git_dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(git_dir.path().join(".git")).unwrap();
    let repo_dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(repo_dir.path().join(".repo")).unwrap();
    let subproject_dir = repo_dir.path().join("frameworks").join("base");
    std::fs::create_dir_all(subproject_dir.join(".git")).unwrap();
    let file_in_git = git_dir.path().join("README.md");
    std::fs::write(&file_in_git, "hello\n").unwrap();

    let ctx = egui::Context::default();
    let mut app = ContraApp::new(
        &ctx,
        LaunchTarget::RepoTop {
            repo_top: repo_dir.path().to_path_buf(),
        },
        test_loaded_settings(),
        1.0,
    );
    let expected_repo = repo_dir.path().to_string_lossy().into_owned();
    let expected_git = git_dir.path().to_string_lossy().into_owned();
    assert_eq!(app.settings.recent_git_repo_dirs, vec![expected_repo.clone()]);
    assert!(app.prefs_dirty);

    // Drilling into an Android repo subproject must not pollute the recent list.
    app.prefs_dirty = false;
    app.open_repo_top_action(
        &ctx,
        RepoTopOpenAction::GitLog {
            rel_path: PathBuf::from("frameworks/base"),
            repo_root: subproject_dir.clone(),
            background: false,
        },
        true,
    );
    app.open_repo_top_action(
        &ctx,
        RepoTopOpenAction::LocalDiff {
            rel_path: PathBuf::from("frameworks/base"),
            repo_root: subproject_dir,
        },
        true,
    );
    assert_eq!(app.settings.recent_git_repo_dirs, vec![expected_repo.clone()]);
    assert!(!app.prefs_dirty);

    // Opening a single-file git diff must not pollute the recent list.
    app.open_target_with_activation(
        &ctx,
        LaunchTarget::GitFile {
            repo_root: git_dir.path().to_path_buf(),
            rel_path: PathBuf::from("README.md"),
            abs_path: file_in_git,
            left_label: None,
            right_label: None,
        },
        PrefetchedTargetWork::None,
        true,
    );
    assert_eq!(app.settings.recent_git_repo_dirs, vec![expected_repo.clone()]);
    assert!(!app.prefs_dirty);

    // Opening a commit diff from a GitLog tab must not pollute the recent list.
    app.open_git_log_diff(
        &ctx,
        GitLogOpenDiff {
            request: GitDiffRequest::status(git_dir.path().to_path_buf()),
        },
        true,
    );
    assert_eq!(app.settings.recent_git_repo_dirs, vec![expected_repo.clone()]);
    assert!(!app.prefs_dirty);

    // Opening a top-level GitLog records it at the front of the recent list.
    app.open_target_with_activation(
        &ctx,
        LaunchTarget::GitLog {
            repo_root: git_dir.path().to_path_buf(),
            subdir: Some(PathBuf::from("src")),
        },
        PrefetchedTargetWork::None,
        true,
    );
    assert_eq!(
        app.settings.recent_git_repo_dirs,
        vec![expected_git, expected_repo]
    );
    assert!(app.prefs_dirty);
}

#[test]
fn deferred_git_diff_records_resolved_repo_root_and_ignores_failures() {
    let resolved_dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(resolved_dir.path().join(".git")).unwrap();
    let placeholder_dir = resolved_dir.path().join("subdir");
    std::fs::create_dir_all(&placeholder_dir).unwrap();
    let resolved_root = crate::git_vcs::normalize_canonical_path(
        resolved_dir
            .path()
            .canonicalize()
            .unwrap_or_else(|_| resolved_dir.path().to_path_buf()),
    );
    let expected_root = resolved_root.to_string_lossy().into_owned();

    let make_deferred_app = |ctx: &egui::Context,
                             result: crate::git_vcs::GitScanResult|
     -> ContraApp {
        let spec = GitDiffCliSpec::new(placeholder_dir.clone(), Vec::new(), false, false, false)
            .unwrap();
        let placeholder = spec.placeholder_request();
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(result).unwrap();
        let handle = crate::git_vcs::GitScanHandle {
            rx,
            cancel: Arc::new(crate::git_vcs::LfsCancelToken::new()),
        };
        let mut prefetch = StartupPrefetch::empty();
        prefetch.work = PrefetchedTargetWork::GitScan {
            request: Box::new(placeholder),
            pending_cli: Some(spec.clone()),
            handle,
        };
        ContraApp::new_with_prefetch(
            ctx,
            LaunchTarget::GitDiffDeferred(spec),
            test_loaded_settings(),
            1.0,
            prefetch,
        )
    };

    // 1. Resolution during normal `render_tab_entry` records the resolved root.
    let ctx = egui::Context::default();
    let mut app = make_deferred_app(
        &ctx,
        crate::git_vcs::GitScanResult {
            resolved_request: Some(GitDiffRequest::status(resolved_root.clone())),
            entries: Ok(Vec::new()),
            tree: Vec::new(),
            header_summary: None,
            elapsed_ms: 0.0,
            cancelled: false,
        },
    );
    assert!(app.settings.recent_git_repo_dirs.is_empty());
    let _ = run_app_frame(&ctx, &mut app, Vec::new(), false);
    assert_eq!(
        app.settings.recent_git_repo_dirs,
        vec![expected_root.clone()]
    );
    assert!(app.prefs_dirty);

    // 2. Resolution during `show_active_tab_loading_chrome` also records it.
    let ctx_loading = egui::Context::default();
    let mut loading_app = make_deferred_app(
        &ctx_loading,
        crate::git_vcs::GitScanResult {
            resolved_request: Some(GitDiffRequest::status(resolved_root.clone())),
            entries: Ok(Vec::new()),
            tree: Vec::new(),
            header_summary: None,
            elapsed_ms: 0.0,
            cancelled: false,
        },
    );
    loading_app.awaiting_startup_fonts = true;
    let _ = run_app_frame(&ctx_loading, &mut loading_app, Vec::new(), false);
    assert_eq!(loading_app.settings.recent_git_repo_dirs, vec![expected_root]);
    assert!(loading_app.prefs_dirty);

    // 3. Failed deferred resolution does not record the unresolved placeholder path.
    let ctx_err = egui::Context::default();
    let mut err_app = make_deferred_app(
        &ctx_err,
        crate::git_vcs::GitScanResult {
            resolved_request: None,
            entries: Err("not a git repository".into()),
            tree: Vec::new(),
            header_summary: None,
            elapsed_ms: 0.0,
            cancelled: false,
        },
    );
    let _ = run_app_frame(&ctx_err, &mut err_app, Vec::new(), false);
    assert!(err_app.settings.recent_git_repo_dirs.is_empty());
    assert!(!err_app.prefs_dirty);
}

#[test]
fn launcher_shows_recent_git_repo_dirs_and_opens_or_removes_on_click() {
    let repo_a = tempfile::tempdir().unwrap();
    std::fs::create_dir(repo_a.path().join(".repo")).unwrap();
    let repo_b = tempfile::tempdir().unwrap();
    std::fs::create_dir(repo_b.path().join(".repo")).unwrap();
    let missing_dir = repo_a.path().join("does_not_exist");

    let canon_dir = |p: &Path| {
        crate::git_vcs::normalize_canonical_path(p.canonicalize().unwrap_or_else(|_| p.to_path_buf()))
            .to_string_lossy()
            .into_owned()
    };
    let path_a = canon_dir(repo_a.path());
    let path_b = canon_dir(repo_b.path());
    let path_missing = missing_dir.to_string_lossy().into_owned();

    let ctx = egui::Context::default();
    let mut loaded = test_loaded_settings();
    loaded.settings.recent_git_repo_dirs =
        vec![path_a.clone(), path_b.clone(), path_missing.clone()];
    let mut app = ContraApp::new(&ctx, LaunchTarget::Empty, loaded, 1.0);
    // Default launcher mode is TwoWayFile; recent git/repo dirs must still be shown.
    assert!(matches!(
        &app.tabs[0].kind,
        Tab::Launcher(state) if state.mode == LauncherMode::TwoWayFile
    ));

    let out = run_app_frame(&ctx, &mut app, Vec::new(), false);
    assert!(
        find_label_center(&out.shapes, "Recent Git / Repo Directories").is_some(),
        "blank new tab should display Recent Git / Repo Directories section"
    );
    assert!(
        find_label_center(&out.shapes, "Ctrl+1..9 to open").is_some(),
        "blank new tab should display Ctrl+1..9 to open hint"
    );

    let find_text_containing = |shapes: &[egui::epaint::ClippedShape], needle: &str| {
        fn visit(shape: &egui::epaint::Shape, needle: &str) -> Option<egui::Pos2> {
            match shape {
                egui::epaint::Shape::Text(ts) if ts.galley.text().contains(needle) => {
                    Some(ts.galley.rect.translate(ts.pos.to_vec2()).center())
                }
                egui::epaint::Shape::Vec(list) => list.iter().find_map(|s| visit(s, needle)),
                _ => None,
            }
        }
        shapes.iter().find_map(|cs| visit(&cs.shape, needle))
    };

    // Clicking a missing recent directory reports an error on the launcher tab.
    let missing_pos = find_text_containing(&out.shapes, "does_not_exist")
        .expect("missing recent entry should be rendered");
    let _ = run_app_frame(
        &ctx,
        &mut app,
        vec![
            egui::Event::PointerMoved(missing_pos),
            egui::Event::PointerButton {
                pos: missing_pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: Modifiers::NONE,
            },
            egui::Event::PointerButton {
                pos: missing_pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: Modifiers::NONE,
            },
        ],
        false,
    );
    assert_eq!(app.tabs.len(), 1);
    assert_eq!(app.active, 0);
    assert!(matches!(
        &app.tabs[0].kind,
        Tab::Launcher(state) if state.error.is_some()
    ));

    // Clicking the × button removes the entry and marks settings dirty.
    let out_after_err = run_app_frame(&ctx, &mut app, Vec::new(), false);
    let remove_pos = find_all_label_centers(&out_after_err.shapes, "×")
        .into_iter()
        .max_by(|a, b| a.y.total_cmp(&b.y))
        .expect("remove button for last recent entry should be rendered");
    app.prefs_dirty = false;
    let _ = run_app_frame(
        &ctx,
        &mut app,
        vec![
            egui::Event::PointerMoved(remove_pos),
            egui::Event::PointerButton {
                pos: remove_pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: Modifiers::NONE,
            },
            egui::Event::PointerButton {
                pos: remove_pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: Modifiers::NONE,
            },
        ],
        false,
    );
    assert_eq!(app.settings.recent_git_repo_dirs, vec![path_a.clone(), path_b.clone()]);
    assert!(app.prefs_dirty);

    // Clicking the second valid entry opens it in a new active tab, keeps the
    // launcher tab open, and promotes it to index 0 of recent_git_repo_dirs.
    let out_ready = run_app_frame(&ctx, &mut app, Vec::new(), false);
    let name_b = repo_b.path().file_name().unwrap().to_string_lossy().into_owned();
    let entry_b_pos = find_text_containing(&out_ready.shapes, &name_b)
        .expect("second recent entry should be rendered");
    let _ = run_app_frame(
        &ctx,
        &mut app,
        vec![
            egui::Event::PointerMoved(entry_b_pos),
            egui::Event::PointerButton {
                pos: entry_b_pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: Modifiers::NONE,
            },
            egui::Event::PointerButton {
                pos: entry_b_pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: Modifiers::NONE,
            },
        ],
        false,
    );
    assert_eq!(app.tabs.len(), 2);
    assert_eq!(app.active, 1);
    assert!(matches!(&app.tabs[0].kind, Tab::Launcher(_)));
    assert!(matches!(&app.tabs[1].kind, Tab::RepoTop(_)));
    assert_eq!(app.settings.recent_git_repo_dirs, vec![path_b, path_a]);

    // On Unix, clicking a symlinked recent entry replaces the symlink spelling
    // with the canonical root rather than duplicating it.
    #[cfg(unix)]
    {
        let link_parent = tempfile::tempdir().unwrap();
        let symlink_path = link_parent.path().join("repo_link");
        std::os::unix::fs::symlink(repo_a.path(), &symlink_path).unwrap();
        let symlink_str = symlink_path.to_string_lossy().into_owned();
        let canon_a = canon_dir(repo_a.path());

        let ctx_sym = egui::Context::default();
        let mut loaded_sym = test_loaded_settings();
        loaded_sym.settings.recent_git_repo_dirs = vec![symlink_str];
        let mut sym_app = ContraApp::new(&ctx_sym, LaunchTarget::Empty, loaded_sym, 1.0);
        let out_sym = run_app_frame(&ctx_sym, &mut sym_app, Vec::new(), false);
        let link_pos = find_text_containing(&out_sym.shapes, "repo_link")
            .expect("symlinked recent entry should be rendered");
        let _ = run_app_frame(
            &ctx_sym,
            &mut sym_app,
            vec![
                egui::Event::PointerMoved(link_pos),
                egui::Event::PointerButton {
                    pos: link_pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos: link_pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: Modifiers::NONE,
                },
            ],
            false,
        );
        assert_eq!(sym_app.tabs.len(), 2);
        assert_eq!(sym_app.active, 1);
        assert!(matches!(&sym_app.tabs[0].kind, Tab::Launcher(_)));
        assert!(matches!(&sym_app.tabs[1].kind, Tab::RepoTop(_)));
        assert_eq!(sym_app.settings.recent_git_repo_dirs, vec![canon_a]);
    }
}

#[test]
fn launcher_recent_entry_keyboard_tab_opens_before_remove_and_does_not_submit_compare() {
    let repo_dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(repo_dir.path().join(".repo")).unwrap();
    let file_dir = tempfile::tempdir().unwrap();
    let f1 = file_dir.path().join("a.txt");
    let f2 = file_dir.path().join("b.txt");
    std::fs::write(&f1, "a\n").unwrap();
    std::fs::write(&f2, "b\n").unwrap();

    let ctx = egui::Context::default();
    let mut state = LauncherState {
        mode: LauncherMode::TwoWayFile,
        path_a: f1.display().to_string(),
        path_b: f2.display().to_string(),
        ..LauncherState::default()
    };
    let mut recent = vec![repo_dir.path().to_string_lossy().into_owned()];

    let run = |state: &mut LauncherState, recent: &mut Vec<String>, events: Vec<egui::Event>| {
        let mut launched = None;
        let _ = ctx.run(
            egui::RawInput {
                events,
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    launched = show_launcher(ui, state, recent, true);
                });
            },
        );
        launched
    };

    // Initial layout frame.
    assert!(run(&mut state, &mut recent, Vec::new()).is_none());
    // Tab past 5 mode buttons + 2 path inputs + Compare button (8 tabs) to land
    // on the first recent directory's open button (not its remove button).
    for _ in 0..9 {
        assert!(
            run(
                &mut state,
                &mut recent,
                vec![key_press_event(Key::Tab, Modifiers::NONE)]
            )
            .is_none()
        );
    }
    let launched = run(
        &mut state,
        &mut recent,
        vec![key_press_event(Key::Enter, Modifiers::NONE)],
    );
    assert!(
        matches!(launched, Some(LaunchTarget::RepoTop { .. })),
        "Tab + Enter after Compare should open the recent repo (not remove it or submit 2-way file compare), got {launched:?}"
    );
    assert_eq!(recent.len(), 1);
}

#[test]
fn detached_launcher_recent_entry_opens_and_removes() {
    let repo_a = tempfile::tempdir().unwrap();
    std::fs::create_dir(repo_a.path().join(".repo")).unwrap();
    let repo_b = tempfile::tempdir().unwrap();
    std::fs::create_dir(repo_b.path().join(".repo")).unwrap();
    let canon_dir = |p: &Path| {
        crate::git_vcs::normalize_canonical_path(p.canonicalize().unwrap_or_else(|_| p.to_path_buf()))
            .to_string_lossy()
            .into_owned()
    };
    let path_a = canon_dir(repo_a.path());
    let path_b = canon_dir(repo_b.path());
    let name_b = repo_b.path().file_name().unwrap().to_string_lossy().into_owned();

    let mut h = ImmediateViewportHarness::new(LaunchTarget::Empty, 2, false);
    h.app.settings.recent_git_repo_dirs = vec![path_a.clone(), path_b.clone()];
    h.app.detach_tab(&h.ctx, 1);
    let vp_id = h.app.detached[0].viewport_id;
    h.frame(vec![]);
    h.frame(vec![]);

    // Remove the first entry via × in the detached launcher window.
    let child_shapes = h
        .state
        .borrow()
        .outputs
        .get(&vp_id)
        .expect("detached launcher output should exist")
        .shapes
        .clone();
    let first_remove = find_all_label_centers(&child_shapes, "×")
        .into_iter()
        .min_by(|a, b| a.y.total_cmp(&b.y))
        .expect("detached launcher should render remove button");
    h.app.prefs_dirty = false;
    h.click_in_child(vp_id, first_remove);
    assert_eq!(h.app.settings.recent_git_repo_dirs, vec![path_b.clone()]);
    assert!(h.app.prefs_dirty);

    // Click the remaining recent entry to open it in a new tab in the main window
    // while keeping the detached launcher window open.
    h.frame(vec![]);
    let child_shapes = h
        .state
        .borrow()
        .outputs
        .get(&vp_id)
        .expect("detached launcher output should exist")
        .shapes
        .clone();
    fn find_containing(shapes: &[egui::epaint::ClippedShape], needle: &str) -> Option<egui::Pos2> {
        fn visit(shape: &egui::epaint::Shape, needle: &str) -> Option<egui::Pos2> {
            match shape {
                egui::epaint::Shape::Text(ts) if ts.galley.text().contains(needle) => {
                    Some(ts.galley.rect.translate(ts.pos.to_vec2()).center())
                }
                egui::epaint::Shape::Vec(list) => list.iter().find_map(|s| visit(s, needle)),
                _ => None,
            }
        }
        shapes.iter().find_map(|cs| visit(&cs.shape, needle))
    }
    let entry_b_pos = find_containing(&child_shapes, &name_b)
        .expect("detached launcher should render remaining recent entry");
    h.click_in_child(vp_id, entry_b_pos);

    assert_eq!(h.app.detached.len(), 1);
    assert_eq!(h.app.tabs.len(), 2);
    assert_eq!(h.app.active, 1);
    assert!(matches!(h.app.tabs[1].kind, Tab::RepoTop(_)));
    assert_eq!(h.app.settings.recent_git_repo_dirs, vec![path_b]);
}

#[test]
fn abbreviate_home_path_and_recent_label_edge_cases() {
    let home = Path::new("/home/alice");
    assert_eq!(
        super::launch::abbreviate_home_path(Path::new("/home/alice"), Some(home)),
        "~"
    );
    assert_eq!(
        super::launch::abbreviate_home_path(Path::new("/home/alice/src/contra"), Some(home)),
        Path::new("~").join("src").join("contra").display().to_string()
    );
    assert_eq!(
        super::launch::abbreviate_home_path(Path::new("/"), Some(home)),
        "/"
    );

    let font = egui::FontId::proportional(13.0);
    let c1 = egui::Color32::WHITE;
    let c2 = egui::Color32::GRAY;
    let root_job = super::launcher::build_recent_dir_label(None, "/", Some(home), &font, c1, c2);
    assert_eq!(root_job.text, "/");

    let numbered_root =
        super::launcher::build_recent_dir_label(Some(1), "/", Some(home), &font, c1, c2);
    assert_eq!(numbered_root.text, "1: /");

    let nl_job = super::launcher::build_recent_dir_label(
        Some(9),
        "/home/alice/my\nrepo\rdir",
        Some(home),
        &font,
        c1,
        c2,
    );
    assert!(!nl_job.text.contains('\n') && !nl_job.text.contains('\r'));
    assert!(nl_job.text.starts_with("9: my repo dir  "));
}

#[test]
fn launcher_recent_dir_ctrl_digit_shortcuts_and_prefixes() {
    let repos: Vec<tempfile::TempDir> = (0..9)
        .map(|_| {
            let d = tempfile::tempdir().unwrap();
            std::fs::create_dir(d.path().join(".repo")).unwrap();
            d
        })
        .collect();
    let canon_dir = |p: &Path| {
        crate::git_vcs::normalize_canonical_path(p.canonicalize().unwrap_or_else(|_| p.to_path_buf()))
            .to_string_lossy()
            .into_owned()
    };
    let paths: Vec<String> = repos.iter().map(|d| canon_dir(d.path())).collect();

    let ctx = egui::Context::default();
    let mut loaded = test_loaded_settings();
    loaded.settings.recent_git_repo_dirs = paths.clone();
    loaded.settings.ui_zoom = 1.3;
    let mut app = ContraApp::new(&ctx, LaunchTarget::Empty, loaded, 1.0);

    let out = run_app_frame(&ctx, &mut app, Vec::new(), false);
    assert!(
        find_label_center(&out.shapes, "Ctrl+1..9 to open").is_some(),
        "launcher should render the Ctrl+1..9 to open hint"
    );
    fn collect_texts(shape: &egui::epaint::Shape, out: &mut Vec<String>) {
        match shape {
            egui::epaint::Shape::Text(ts) => out.push(ts.galley.text().to_owned()),
            egui::epaint::Shape::Vec(list) => {
                for s in list {
                    collect_texts(s, out);
                }
            }
            _ => {}
        }
    }
    let mut texts = Vec::new();
    for cs in &out.shapes {
        collect_texts(&cs.shape, &mut texts);
    }
    for (idx, repo) in repos.iter().enumerate() {
        let name = repo.path().file_name().unwrap().to_string_lossy();
        let prefix = format!("{}: {name}  ", idx + 1);
        assert!(
            texts.iter().any(|t| t.starts_with(&prefix)),
            "expected recent entry {} to start with {prefix:?}, got texts: {texts:?}",
            idx + 1
        );
    }

    // Ctrl+0 must still reset UI zoom instead of opening a recent directory.
    let _ = run_app_frame(
        &ctx,
        &mut app,
        vec![key_press_event(Key::Num0, Modifiers::COMMAND)],
        false,
    );
    assert_eq!(app.tabs.len(), 1);
    assert_eq!(app.active, 0);
    assert!(matches!(&app.tabs[0].kind, Tab::Launcher(_)));
    assert!((app.settings.ui_zoom - DEFAULT_UI_ZOOM).abs() < 1e-4);

    // Extra modifiers (Ctrl+Shift+1, Ctrl+Alt+1) must not open a recent directory.
    for mods in [
        Modifiers::COMMAND.plus(Modifiers::SHIFT),
        Modifiers::COMMAND.plus(Modifiers::ALT),
    ] {
        let _ = run_app_frame(&ctx, &mut app, vec![key_press_event(Key::Num1, mods)], false);
        assert_eq!(app.tabs.len(), 1);
        assert_eq!(app.active, 0);
        assert!(matches!(&app.tabs[0].kind, Tab::Launcher(_)));
    }

    // Blocked while Settings dialog is open.
    app.settings_dialog.open = true;
    let _ = run_app_frame(
        &ctx,
        &mut app,
        vec![key_press_event(Key::Num1, Modifiers::COMMAND)],
        false,
    );
    assert_eq!(app.tabs.len(), 1);
    assert_eq!(app.active, 0);
    assert!(matches!(&app.tabs[0].kind, Tab::Launcher(_)));
    app.settings_dialog.open = false;

    // Blocked while an IME preedit is active in the launcher.
    let _ = run_app_frame(
        &ctx,
        &mut app,
        vec![
            egui::Event::Ime(egui::ImeEvent::Preedit("a".into())),
            key_press_event(Key::Num1, Modifiers::COMMAND),
        ],
        false,
    );
    assert_eq!(app.tabs.len(), 1);
    assert_eq!(app.active, 0);
    assert!(matches!(&app.tabs[0].kind, Tab::Launcher(_)));

    // Ctrl+9 opens the 9th recent directory in a new active tab, keeps the launcher
    // tab open, and promotes the repo to index 0.
    let _ = run_app_frame(
        &ctx,
        &mut app,
        vec![key_press_event(Key::Num9, Modifiers::COMMAND)],
        false,
    );
    assert_eq!(app.tabs.len(), 2);
    assert_eq!(app.active, 1);
    assert!(matches!(&app.tabs[0].kind, Tab::Launcher(_)));
    match &app.tabs[1].kind {
        Tab::RepoTop(repo_tab) => {
            assert_eq!(
                canon_dir(repo_tab.repo_top()),
                paths[8],
                "Ctrl+9 should open the 9th recent repo"
            );
        }
        other => panic!("expected RepoTop tab after Ctrl+9, got {}", other.title()),
    }
    assert_eq!(app.settings.recent_git_repo_dirs[0], paths[8]);
    assert_eq!(
        app.settings.recent_git_repo_dirs.len(),
        crate::settings::MAX_RECENT_GIT_REPO_DIRS
    );

    // Out-of-range Ctrl+digit (e.g. Ctrl+3 with only 2 entries) is a no-op,
    // and Ctrl+2 opens entry 2 even while a launcher TextEdit has focus.
    let ctx2 = egui::Context::default();
    let mut loaded2 = test_loaded_settings();
    loaded2.settings.recent_git_repo_dirs = vec![paths[0].clone(), paths[1].clone()];
    let mut app2 = ContraApp::new(&ctx2, LaunchTarget::Empty, loaded2, 1.0);
    let out2 = run_app_frame(&ctx2, &mut app2, Vec::new(), false);
    // Click directly inside the "Left file:" TextEdit and verify it accepts text.
    let left_label = find_label_center(&out2.shapes, "Left file:")
        .expect("Left file: label should render");
    let text_edit_pos = egui::pos2(left_label.x + 120.0, left_label.y);
    let _ = run_app_frame(&ctx2, &mut app2, primary_click_events(text_edit_pos), false);
    let out_typed = run_app_frame(
        &ctx2,
        &mut app2,
        vec![egui::Event::Text("x".into())],
        false,
    );
    assert!(
        out_typed.platform_output.ime.is_some(),
        "expected launcher TextEdit to hold keyboard focus"
    );
    assert!(matches!(
        &app2.tabs[0].kind,
        Tab::Launcher(state) if state.path_a == "x"
    ));

    // Multi-frame IME preedit must yield to IME on a subsequent bare Enter frame
    // even though single-line TextEdit surrenders focus on Enter.
    let _ = run_app_frame(
        &ctx2,
        &mut app2,
        vec![
            egui::Event::Ime(egui::ImeEvent::Enabled),
            egui::Event::Ime(egui::ImeEvent::Preedit("a".into())),
        ],
        false,
    );
    let _ = run_app_frame(
        &ctx2,
        &mut app2,
        vec![key_press_event(Key::Enter, Modifiers::NONE)],
        false,
    );
    assert!(!app2.settings_dialog.open);
    assert_eq!(app2.tabs.len(), 1);
    assert_eq!(app2.active, 0);
    assert!(matches!(
        &app2.tabs[0].kind,
        Tab::Launcher(state) if state.error.is_none()
    ));

    // Finish the IME session and re-focus the TextEdit before testing Ctrl+digit.
    let _ = run_app_frame(
        &ctx2,
        &mut app2,
        vec![
            egui::Event::Ime(egui::ImeEvent::Preedit(String::new())),
            egui::Event::Ime(egui::ImeEvent::Disabled),
        ],
        false,
    );
    let out_refocused =
        run_app_frame(&ctx2, &mut app2, primary_click_events(text_edit_pos), false);
    assert!(
        out_refocused.platform_output.ime.is_some(),
        "expected launcher TextEdit to be focused before Ctrl+digit checks"
    );
    let path_a_before_ctrl3 = match &app2.tabs[0].kind {
        Tab::Launcher(state) => state.path_a.clone(),
        other => panic!("expected Launcher tab, got {}", other.title()),
    };

    // Ctrl+3 is out of range for 2 recent entries -> stays on launcher without mutating input.
    let _ = run_app_frame(
        &ctx2,
        &mut app2,
        vec![key_press_event(Key::Num3, Modifiers::COMMAND)],
        false,
    );
    assert_eq!(app2.tabs.len(), 1);
    assert_eq!(app2.active, 0);
    assert!(matches!(
        &app2.tabs[0].kind,
        Tab::Launcher(state) if state.path_a == path_a_before_ctrl3 && state.path_b.is_empty()
    ));

    // Ctrl+2 opens entry 2 in a new active tab even with the TextEdit focused.
    let _ = run_app_frame(
        &ctx2,
        &mut app2,
        vec![key_press_event(Key::Num2, Modifiers::COMMAND)],
        false,
    );
    assert_eq!(app2.tabs.len(), 2);
    assert_eq!(app2.active, 1);
    assert!(matches!(&app2.tabs[0].kind, Tab::Launcher(_)));
    match &app2.tabs[1].kind {
        Tab::RepoTop(repo_tab) => assert_eq!(canon_dir(repo_tab.repo_top()), paths[1]),
        other => panic!("expected RepoTop tab after Ctrl+2, got {}", other.title()),
    }
    assert_eq!(
        app2.settings.recent_git_repo_dirs,
        vec![paths[1].clone(), paths[0].clone()]
    );

    // Missing directory activated via Ctrl+1 surfaces an error on the launcher tab.
    let ctx3 = egui::Context::default();
    let mut loaded3 = test_loaded_settings();
    let missing = repos[0].path().join("missing_recent_dir");
    loaded3.settings.recent_git_repo_dirs = vec![missing.to_string_lossy().into_owned()];
    let mut app3 = ContraApp::new(&ctx3, LaunchTarget::Empty, loaded3, 1.0);
    let _ = run_app_frame(&ctx3, &mut app3, Vec::new(), false);
    let _ = run_app_frame(
        &ctx3,
        &mut app3,
        vec![key_press_event(Key::Num1, Modifiers::COMMAND)],
        false,
    );
    assert_eq!(app3.tabs.len(), 1);
    assert_eq!(app3.active, 0);
    assert!(matches!(
        &app3.tabs[0].kind,
        Tab::Launcher(state) if state.error.is_some()
    ));
}

#[test]
fn detached_launcher_ctrl_digit_opens_recent_dir() {
    let repo_a = tempfile::tempdir().unwrap();
    std::fs::create_dir(repo_a.path().join(".repo")).unwrap();
    let repo_b = tempfile::tempdir().unwrap();
    std::fs::create_dir(repo_b.path().join(".repo")).unwrap();
    let canon_dir = |p: &Path| {
        crate::git_vcs::normalize_canonical_path(p.canonicalize().unwrap_or_else(|_| p.to_path_buf()))
            .to_string_lossy()
            .into_owned()
    };
    let path_a = canon_dir(repo_a.path());
    let path_b = canon_dir(repo_b.path());

    let mut h = ImmediateViewportHarness::new(LaunchTarget::Empty, 2, false);
    h.app.settings.recent_git_repo_dirs = vec![path_a.clone(), path_b.clone()];
    h.app.detach_tab(&h.ctx, 1);
    let vp_id = h.app.detached[0].viewport_id;
    h.frame(vec![]);
    h.frame(vec![]);

    h.queue_child_events(vp_id, vec![key_press_event(Key::Num2, Modifiers::COMMAND)]);
    h.frame(vec![]);
    assert_eq!(h.app.detached.len(), 1);
    assert_eq!(h.app.tabs.len(), 2);
    assert_eq!(h.app.active, 1);
    match &h.app.tabs[1].kind {
        Tab::RepoTop(repo_tab) => assert_eq!(canon_dir(repo_tab.repo_top()), path_b),
        other => panic!("expected RepoTop tab after Ctrl+2 in detached launcher, got {}", other.title()),
    }
    assert_eq!(h.app.settings.recent_git_repo_dirs, vec![path_b, path_a.clone()]);

    // In embedded fallback mode (shared root Context), a detached launcher must not
    // steal Ctrl+1 while Settings or a main-window modal is open, and must open a new
    // tab once those blockers are closed while keeping the detached launcher open.
    let mut embedded = TabBarHarness::with_first_tab(
        LaunchTarget::RepoTop {
            repo_top: repo_b.path().to_path_buf(),
        },
        2,
        TabBarPosition::Top,
    );
    embedded.app.settings.recent_git_repo_dirs = vec![path_a.clone()];
    embedded.app.detach_tab(&embedded.ctx, 1);
    embedded.frame(vec![]);
    embedded.frame(vec![]);

    embedded.app.settings_dialog.open = true;
    embedded.frame(vec![key_press_event(Key::Num1, Modifiers::COMMAND)]);
    assert_eq!(
        embedded.app.tabs.len(),
        1,
        "embedded detached launcher must not steal Ctrl+1 while Settings is open"
    );
    embedded.app.settings_dialog.open = false;

    embedded.app.pending_close_id = Some(embedded.app.tabs[0].id);
    embedded.frame(vec![key_press_event(Key::Num1, Modifiers::COMMAND)]);
    assert_eq!(
        embedded.app.tabs.len(),
        1,
        "embedded detached launcher must not steal Ctrl+1 while a main modal is open"
    );
    embedded.app.pending_close_id = None;

    embedded.frame(vec![key_press_event(Key::Num1, Modifiers::COMMAND)]);
    assert_eq!(
        embedded.app.detached.len(),
        1,
        "embedded detached launcher should stay open after launching Ctrl+1"
    );
    assert_eq!(
        embedded.app.tabs.len(),
        2,
        "unblocked topmost embedded detached launcher should open Ctrl+1 in a new tab"
    );
    assert_eq!(embedded.app.active, 1);
    match &embedded.app.tabs[1].kind {
        Tab::RepoTop(repo_tab) => assert_eq!(canon_dir(repo_tab.repo_top()), path_a),
        other => panic!(
            "expected RepoTop tab after Ctrl+1 in embedded detached launcher, got {}",
            other.title()
        ),
    }
}

#[test]
fn launcher_opens_regular_diffs_in_new_tab_and_keeps_launcher_open() {
    let dir = tempfile::tempdir().unwrap();
    let f1 = dir.path().join("left.txt");
    let f2 = dir.path().join("right.txt");
    std::fs::write(&f1, "left\n").unwrap();
    std::fs::write(&f2, "right\n").unwrap();
    let d1 = dir.path().join("dir_left");
    let d2 = dir.path().join("dir_right");
    std::fs::create_dir(&d1).unwrap();
    std::fs::create_dir(&d2).unwrap();

    let ctx = egui::Context::default();
    let mut app = ContraApp::new(&ctx, LaunchTarget::Empty, test_loaded_settings(), 1.0);
    let launcher_id = app.tabs[0].id;
    if let Tab::Launcher(state) = &mut app.tabs[0].kind {
        state.mode = LauncherMode::TwoWayFile;
        state.path_a = f1.display().to_string();
        state.path_b = f2.display().to_string();
    }

    // Launching a 2-way file diff keeps the launcher at tab 0 and activates the new tab 1.
    let _ = run_app_frame(
        &ctx,
        &mut app,
        vec![key_press_event(Key::Enter, Modifiers::NONE)],
        false,
    );
    assert_eq!(app.tabs.len(), 2);
    assert_eq!(app.active, 1);
    assert_eq!(app.tabs[0].id, launcher_id);
    assert!(matches!(&app.tabs[0].kind, Tab::Launcher(_)));
    assert!(matches!(&app.tabs[1].kind, Tab::FileDiff(_)));

    // Returning to the launcher tab allows launching a directory diff in tab 2.
    app.active = 0;
    if let Tab::Launcher(state) = &mut app.tabs[0].kind {
        state.mode = LauncherMode::TwoWayDir;
        state.path_a = d1.display().to_string();
        state.path_b = d2.display().to_string();
    }
    let _ = run_app_frame(
        &ctx,
        &mut app,
        vec![key_press_event(Key::Enter, Modifiers::NONE)],
        false,
    );
    assert_eq!(app.tabs.len(), 3);
    assert_eq!(app.active, 2);
    assert_eq!(app.tabs[0].id, launcher_id);
    assert!(matches!(&app.tabs[0].kind, Tab::Launcher(_)));
    assert!(matches!(&app.tabs[1].kind, Tab::FileDiff(_)));
    assert!(matches!(&app.tabs[2].kind, Tab::DirDiff(_)));
}

#[test]
fn markdown_cli_fallback_launcher_and_tab_restore_work_end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let md_path = dir.path().join("notes.md");
    std::fs::write(&md_path, "# Title\n\n- item 1\n- item 2\n").unwrap();
    let txt_path = dir.path().join("plain.txt");
    std::fs::write(&txt_path, "plain\n").unwrap();

    // Outside a Git repo, a single `.md` file falls back to standalone Markdown viewer,
    // while a non-Markdown file still reports the Git repo error.
    let target = LaunchTarget::from_cli_with_cwd(
        vec![md_path.clone()],
        Vec::new(),
        None,
        Some(dir.path()),
    )
    .expect("standalone .md outside git repo should open Markdown viewer");
    assert!(matches!(target, LaunchTarget::Markdown { ref path } if path == &md_path));
    assert!(
        LaunchTarget::from_cli_with_cwd(vec![txt_path], Vec::new(), None, Some(dir.path()))
            .is_err()
    );

    // Explicit `markdown_for_file` validates missing paths and directories.
    assert!(LaunchTarget::markdown_for_file(dir.path().to_path_buf()).is_err());
    assert!(LaunchTarget::markdown_for_file(dir.path().join("missing.md")).is_err());

    // Launcher Markdown mode opens a `Tab::MarkdownView` in a new active tab while
    // keeping the launcher tab open.
    let ctx = egui::Context::default();
    let mut app = ContraApp::new(&ctx, LaunchTarget::Empty, test_loaded_settings(), 1.0);
    if let Tab::Launcher(state) = &mut app.tabs[0].kind {
        state.mode = LauncherMode::Markdown;
        state.path_a = md_path.display().to_string();
    }
    let _ = run_app_frame(
        &ctx,
        &mut app,
        vec![key_press_event(Key::Enter, Modifiers::NONE)],
        false,
    );
    assert_eq!(app.tabs.len(), 2);
    assert_eq!(app.active, 1);
    assert!(matches!(&app.tabs[0].kind, Tab::Launcher(_)));
    assert!(matches!(&app.tabs[1].kind, Tab::MarkdownView(tab) if tab.path() == md_path));

    // Close the Markdown tab (leaving the launcher tab) and restore via Shift+Ctrl+T.
    app.force_close_tab(&ctx, 1);
    assert_eq!(app.tabs.len(), 1);
    assert!(app.restore_closed_tab(&ctx, true));
    assert_eq!(app.tabs.len(), 2);
    assert!(matches!(&app.tabs[1].kind, Tab::MarkdownView(tab) if tab.path() == md_path));

    // Detach and reattach the Markdown viewer tab.
    let mut h = ImmediateViewportHarness::new(LaunchTarget::Markdown { path: md_path.clone() }, 2, false);
    h.app.detach_tab(&h.ctx, 0);
    assert_eq!(h.app.detached.len(), 1);
    let vp_id = h.app.detached[0].viewport_id;
    h.frame(vec![]);
    h.queue_child_events(vp_id, vec![key_press_event(Key::Enter, Modifiers::ALT)]);
    h.frame(vec![]);
    assert!(h.app.detached.is_empty());
    assert!(matches!(&h.app.tabs[0].kind, Tab::MarkdownView(tab) if tab.path() == md_path));

    // DirDiff context menu "Preview Markdown" opens a MarkdownViewTab via ContraApp.
    let left_dir = dir.path().join("left_dir");
    let right_dir = dir.path().join("right_dir");
    std::fs::create_dir_all(&left_dir).unwrap();
    std::fs::create_dir_all(&right_dir).unwrap();
    let left_md = left_dir.join("doc.md");
    std::fs::write(&left_md, "# Doc\n").unwrap();

    let ctx_dir = egui::Context::default();
    let mut dir_app = ContraApp::new(
        &ctx_dir,
        LaunchTarget::Dirs {
            left: left_dir,
            right: right_dir,
        },
        test_loaded_settings(),
        1.0,
    );
    let mut opened = false;
    for _ in 0..200 {
        let out = run_app_frame(&ctx_dir, &mut dir_app, Vec::new(), false);
        if let Some(row_pos) = find_label_center(&out.shapes, "doc.md") {
            let _ = run_app_frame(
                &ctx_dir,
                &mut dir_app,
                vec![
                    egui::Event::PointerMoved(row_pos),
                    egui::Event::PointerButton {
                        pos: row_pos,
                        button: egui::PointerButton::Secondary,
                        pressed: true,
                        modifiers: Modifiers::NONE,
                    },
                    egui::Event::PointerButton {
                        pos: row_pos,
                        button: egui::PointerButton::Secondary,
                        pressed: false,
                        modifiers: Modifiers::NONE,
                    },
                ],
                false,
            );
            let menu_out = run_app_frame(&ctx_dir, &mut dir_app, Vec::new(), false);
            let menu_pos = find_label_center(&menu_out.shapes, "Preview Markdown")
                .expect("DirDiff context menu should offer Preview Markdown");
            let _ = run_app_frame(
                &ctx_dir,
                &mut dir_app,
                vec![
                    egui::Event::PointerMoved(menu_pos),
                    egui::Event::PointerButton {
                        pos: menu_pos,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: Modifiers::NONE,
                    },
                    egui::Event::PointerButton {
                        pos: menu_pos,
                        button: egui::PointerButton::Primary,
                        pressed: false,
                        modifiers: Modifiers::NONE,
                    },
                ],
                false,
            );
            opened = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(opened);
    assert_eq!(dir_app.tabs.len(), 2);
    assert!(matches!(
        &dir_app.tabs[dir_app.active].kind,
        Tab::MarkdownView(tab) if tab.path() == left_md
    ));
}

#[test]
fn wheel_scroll_speed_plugin_scales_scroll_by_setting_across_units_viewports_and_multipass() {
    #[derive(Clone, Copy)]
    struct ScrollProbe {
        viewport_id: egui::ViewportId,
        unit: egui::MouseWheelUnit,
        delta: egui::Vec2,
        modifiers: Modifiers,
        request_discard_pass0: bool,
        with_scroll_area: bool,
    }

    impl ScrollProbe {
        fn line(delta: egui::Vec2) -> Self {
            Self {
                viewport_id: egui::ViewportId::ROOT,
                unit: egui::MouseWheelUnit::Line,
                delta,
                modifiers: Modifiers::NONE,
                request_discard_pass0: false,
                with_scroll_area: false,
            }
        }

        fn point(delta: egui::Vec2) -> Self {
            Self {
                unit: egui::MouseWheelUnit::Point,
                ..Self::line(delta)
            }
        }
    }

    struct ScrollSample {
        first_frame: egui::Vec2,
        total: egui::Vec2,
        zoom: f32,
        scroll_area_offset_y: f32,
    }

    let measure_scroll = |ctx: &egui::Context, clock: &mut f64, probe: ScrollProbe| -> ScrollSample {
        let screen = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(800.0, 600.0));
        let hover = egui::pos2(200.0, 200.0);
        let make_raw = |time: f64, events: Vec<egui::Event>| {
            let mut raw = egui::RawInput {
                viewport_id: probe.viewport_id,
                time: Some(time),
                predicted_dt: 1.0 / 60.0,
                screen_rect: Some(screen),
                focused: true,
                events,
                ..Default::default()
            };
            raw.viewports.entry(probe.viewport_id).or_default();
            raw
        };

        let mut first_frame = egui::Vec2::ZERO;
        let mut total = egui::Vec2::ZERO;
        let mut zoom = 1.0_f32;
        let mut scroll_area_offset_y = 0.0_f32;

        // Prime frame so `stable_dt` and pointer hover are established before wheel input.
        *clock += 1.0 / 60.0;
        let prime_events = if probe.with_scroll_area {
            vec![egui::Event::PointerMoved(hover)]
        } else {
            Vec::new()
        };
        let _ = ctx.run(make_raw(*clock, prime_events), |ctx| {
            if probe.with_scroll_area {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let out = egui::ScrollArea::vertical()
                        .id_salt(("wheel_test_scroll", probe.viewport_id))
                        .show(ui, |ui| {
                            ui.allocate_space(egui::vec2(400.0, 4000.0));
                        });
                    scroll_area_offset_y = out.state.offset.y;
                });
            }
        });

        for frame in 0..40 {
            *clock += 1.0 / 60.0;
            let events = if frame == 0 {
                vec![egui::Event::MouseWheel {
                    unit: probe.unit,
                    delta: probe.delta,
                    modifiers: probe.modifiers,
                }]
            } else {
                Vec::new()
            };
            let mut discarded_this_frame = false;
            let _ = ctx.run(make_raw(*clock, events), |ctx| {
                let (scroll, z) = ctx.input(|i| (i.smooth_scroll_delta, i.zoom_delta()));
                if frame == 0 {
                    first_frame += scroll;
                }
                total += scroll;
                zoom *= z;
                if probe.with_scroll_area {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let out = egui::ScrollArea::vertical()
                            .id_salt(("wheel_test_scroll", probe.viewport_id))
                            .show(ui, |ui| {
                                ui.allocate_space(egui::vec2(400.0, 4000.0));
                            });
                        scroll_area_offset_y = out.state.offset.y;
                    });
                }
                if probe.request_discard_pass0 && frame == 0 && !discarded_this_frame {
                    discarded_this_frame = true;
                    ctx.request_discard("verify multipass does not double-scale scroll");
                }
            });
        }
        ScrollSample {
            first_frame,
            total,
            zoom,
            scroll_area_offset_y,
        }
    };
    let measure_baseline = |probe: ScrollProbe| -> ScrollSample {
        let mut clock = 1.0;
        measure_scroll(&egui::Context::default(), &mut clock, probe)
    };

    let line_probe = ScrollProbe::line(egui::vec2(0.0, -1.0));
    let point_probe = ScrollProbe::point(egui::vec2(0.0, -15.0));
    let child_vp = egui::ViewportId::from_hash_of("detached_wheel_test");
    let small_child_probe = ScrollProbe {
        viewport_id: child_vp,
        ..ScrollProbe::point(egui::vec2(0.0, -4.0))
    };
    let horiz_probe = ScrollProbe {
        modifiers: Modifiers::SHIFT,
        ..line_probe
    };
    let zoom_probe = ScrollProbe {
        modifiers: Modifiers::COMMAND,
        ..ScrollProbe::line(egui::vec2(0.0, 1.0))
    };
    let multipass_probe = ScrollProbe {
        request_discard_pass0: true,
        ..line_probe
    };
    let area_probe = ScrollProbe {
        with_scroll_area: true,
        ..line_probe
    };

    let base_line = measure_baseline(line_probe);
    let base_point = measure_baseline(point_probe);
    let base_small = measure_baseline(small_child_probe);
    let base_horiz = measure_baseline(horiz_probe);
    let base_zoom = measure_baseline(zoom_probe);
    let base_multipass = measure_baseline(multipass_probe);
    let base_area = measure_baseline(area_probe);

    // Default ContraApp uses DEFAULT_WHEEL_SCROLL_SPEED (3x).
    let ctx_app = egui::Context::default();
    let mut app = ContraApp::new(&ctx_app, LaunchTarget::Empty, test_loaded_settings(), 1.0);
    assert_eq!(app.settings.wheel_scroll_speed, DEFAULT_WHEEL_SCROLL_SPEED);
    // Re-applying the same setting must update the existing plugin rather than compounding it.
    apply_wheel_scroll_speed(&ctx_app, DEFAULT_WHEEL_SCROLL_SPEED);

    let mut app_clock = 1.0;
    let app_line = measure_scroll(&ctx_app, &mut app_clock, line_probe);
    assert!(base_line.total.y < -10.0);
    assert!(
        (app_line.total.y - base_line.total.y * DEFAULT_WHEEL_SCROLL_SPEED).abs() < 1e-3,
        "expected 3x line scroll: app={} base={}",
        app_line.total.y,
        base_line.total.y
    );

    // Wayland / high-res mouse Point delta (>= 8pt, smoothed).
    let app_point = measure_scroll(&ctx_app, &mut app_clock, point_probe);
    assert!(
        (app_point.total.y - base_point.total.y * DEFAULT_WHEEL_SCROLL_SPEED).abs() < 1e-3,
        "expected 3x smoothed point scroll: app={} base={}",
        app_point.total.y,
        base_point.total.y
    );

    // Small trackpad Point delta (< 8pt, immediate / unsmoothed) stays single-frame
    // and scaled by 3x on a detached child viewport as well.
    let mut child_clock = 1.0;
    let app_small = measure_scroll(&ctx_app, &mut child_clock, small_child_probe);
    assert_eq!(base_small.first_frame, base_small.total);
    assert_eq!(
        app_small.first_frame, app_small.total,
        "small Point delta must stay single-frame (unsmoothed)"
    );
    assert!(
        (app_small.first_frame.y - base_small.first_frame.y * DEFAULT_WHEEL_SCROLL_SPEED).abs()
            < 1e-3,
        "expected 3x single-frame point scroll on child viewport: app={} base={}",
        app_small.first_frame.y,
        base_small.first_frame.y
    );

    // Shift+wheel horizontal scroll is scaled consistently.
    let app_horiz = measure_scroll(&ctx_app, &mut app_clock, horiz_probe);
    assert_eq!(app_horiz.total.y, 0.0);
    assert!(
        (app_horiz.total.x - base_horiz.total.x * DEFAULT_WHEEL_SCROLL_SPEED).abs() < 1e-3,
        "expected 3x Shift+wheel horizontal scroll: app={} base={}",
        app_horiz.total.x,
        base_horiz.total.x
    );

    // Ctrl/Cmd + wheel zoom stays at 1x zoom speed and produces zero scroll.
    let app_zoom = measure_scroll(&ctx_app, &mut app_clock, zoom_probe);
    assert_eq!(base_zoom.total, egui::Vec2::ZERO);
    assert_eq!(app_zoom.total, egui::Vec2::ZERO);
    assert!(base_zoom.zoom > 1.0);
    assert!(
        (app_zoom.zoom - base_zoom.zoom).abs() < 1e-4,
        "zoom speed should stay 1x: app={} base={}",
        app_zoom.zoom,
        base_zoom.zoom
    );

    // Multi-pass frame (`ctx.request_discard`) must not compound the multiplier.
    let multipass_app = measure_scroll(&ctx_app, &mut app_clock, multipass_probe);
    assert!(
        (multipass_app.total.y - base_multipass.total.y * DEFAULT_WHEEL_SCROLL_SPEED).abs() < 1e-3,
        "multipass discard must not double-scale scroll: app={} base={}",
        multipass_app.total.y,
        base_multipass.total.y
    );

    // Real ScrollArea advances 3x as far at default setting, and updates live when
    // `settings.wheel_scroll_speed` changes (e.g. to 1x and 10x).
    let app_area_3x = measure_scroll(&ctx_app, &mut app_clock, area_probe);
    assert!(base_area.scroll_area_offset_y > 10.0);
    assert!(
        (app_area_3x.scroll_area_offset_y
            - base_area.scroll_area_offset_y * DEFAULT_WHEEL_SCROLL_SPEED)
            .abs()
            < 1e-2,
        "expected ScrollArea offset 3x: app={} base={}",
        app_area_3x.scroll_area_offset_y,
        base_area.scroll_area_offset_y
    );

    // End-to-end live sync: open Settings, step the Wheel scroll speed slider up to 10x,
    // close Settings, and verify `prefs_dirty` is set and the plugin reflects 10x immediately.
    let run_settings_frame = |app: &mut ContraApp, clock: &mut f64, events: Vec<egui::Event>| {
        *clock += 1.0 / 60.0;
        let mut raw = egui::RawInput {
            time: Some(*clock),
            predicted_dt: 1.0 / 60.0,
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1000.0, 700.0),
            )),
            focused: true,
            events,
            ..Default::default()
        };
        app.preprocess_raw_input(&ctx_app, &mut raw);
        ctx_app.run(raw, |ctx| app.update_ui(ctx))
    };
    app.open_settings_dialog(&ctx_app);
    let _ = run_settings_frame(&mut app, &mut app_clock, Vec::new());
    let mut found_slider = false;
    for _ in 0..25 {
        let _ = run_settings_frame(
            &mut app,
            &mut app_clock,
            vec![key_press_event(Key::Tab, Modifiers::NONE)],
        );
        // Skip the active Settings tab strip so ArrowRight does not switch tabs.
        if ctx_app.memory(|m| m.focused())
            == Some(egui::Id::new(crate::settings_view::SETTINGS_ACTIVE_TAB_ID))
        {
            continue;
        }
        let before = app.settings.wheel_scroll_speed;
        let _ = run_settings_frame(
            &mut app,
            &mut app_clock,
            vec![key_press_event(Key::ArrowRight, Modifiers::NONE)],
        );
        if app.settings.wheel_scroll_speed > before {
            found_slider = true;
            break;
        }
    }
    assert!(found_slider, "Settings UI tab must expose Wheel scroll speed slider");
    for _ in 0..20 {
        let _ = run_settings_frame(
            &mut app,
            &mut app_clock,
            vec![key_press_event(Key::ArrowRight, Modifiers::NONE)],
        );
    }
    assert!((app.settings.wheel_scroll_speed - 10.0).abs() < 1e-4);
    assert!(
        app.prefs_dirty,
        "changing wheel_scroll_speed in Settings must mark prefs_dirty"
    );
    app.settings_dialog.open = false;
    let app_line_10x = measure_scroll(&ctx_app, &mut app_clock, line_probe);
    assert!(
        (app_line_10x.total.y - base_line.total.y * 10.0).abs() < 1e-3,
        "expected 10x line scroll after live Settings update: app={} base={}",
        app_line_10x.total.y,
        base_line.total.y
    );

    // Setting 1x matches stock egui exactly.
    apply_wheel_scroll_speed(&ctx_app, 1.0);
    let app_line_1x = measure_scroll(&ctx_app, &mut app_clock, line_probe);
    assert!(
        (app_line_1x.total.y - base_line.total.y).abs() < 1e-3,
        "expected 1x line scroll to match baseline: app={} base={}",
        app_line_1x.total.y,
        base_line.total.y
    );
}

fn wait_tab_loaded_in_app(ctx: &egui::Context, app: &mut ContraApp, tab_idx: usize) {
    for _ in 0..200 {
        app.active = tab_idx;
        let _ = ctx.run(egui::RawInput::default(), |ctx| app.update_ui(ctx));
        let done = match &app.tabs[tab_idx].kind {
            Tab::FileDiff(t) => !t.is_loading(),
            Tab::MarkdownView(m) => !m.is_loading(),
            _ => true,
        };
        if done {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    panic!("tab {tab_idx} did not finish loading");
}

#[test]
fn shared_buffer_syncs_edits_undo_redo_save_and_reload_across_diff_tabs() {
    let dir = tempfile::tempdir().unwrap();
    let file_a = dir.path().join("a.txt");
    let file_b = dir.path().join("b.txt");
    let file_c = dir.path().join("c.txt");
    std::fs::write(&file_a, "alpha\n").unwrap();
    std::fs::write(&file_b, "beta\n").unwrap();
    std::fs::write(&file_c, "gamma\n").unwrap();

    let ctx = egui::Context::default();
    let mut app = ContraApp::new(
        &ctx,
        LaunchTarget::Files {
            paths: vec![file_a.clone(), file_b.clone()],
            labels: Vec::new(),
            output: None,
        },
        test_loaded_settings(),
        1.0,
    );
    wait_tab_loaded_in_app(&ctx, &mut app, 0);

    // Edit file A in Tab 0 before opening Tab 1.
    if let Tab::FileDiff(tab0) = &mut app.tabs[0].kind {
        assert!(tab0.edit_pane_for_test(0, "alpha edited\n"));
    }
    assert!(app.tabs[0].kind.has_unsaved());

    // Open Tab 1 comparing file A vs file C: pane 0 must reuse Tab 0's live buffer immediately.
    app.open_target_with_prefetch(
        &ctx,
        LaunchTarget::Files {
            paths: vec![file_a.clone(), file_c.clone()],
            labels: Vec::new(),
            output: None,
        },
        PrefetchedTargetWork::None,
    );
    wait_tab_loaded_in_app(&ctx, &mut app, 1);

    let (doc0, doc1, text1) = match (&app.tabs[0].kind, &app.tabs[1].kind) {
        (Tab::FileDiff(t0), Tab::FileDiff(t1)) => (
            t0.pane_doc_id_for_test(0),
            t1.pane_doc_id_for_test(0),
            t1.pane_text_for_test(0),
        ),
        _ => panic!("expected FileDiff tabs"),
    };
    assert_eq!(doc0, doc1);
    assert_eq!(text1.as_deref(), Some("alpha edited\n"));
    assert!(app.tabs[1].kind.has_unsaved());

    // Undo in Tab 1 reverses the edit made in Tab 0 (shared undo buffer).
    if let Tab::FileDiff(tab1) = &mut app.tabs[1].kind {
        assert!(tab1.undo_last_for_test());
    }
    if let Tab::FileDiff(tab0) = &app.tabs[0].kind {
        assert_eq!(tab0.pane_text_for_test(0).as_deref(), Some("alpha\n"));
    }
    assert!(!app.tabs[0].kind.has_unsaved());
    assert!(!app.tabs[1].kind.has_unsaved());

    // Redo in Tab 0 reapplies the edit, visible in Tab 1.
    if let Tab::FileDiff(tab0) = &mut app.tabs[0].kind {
        assert!(tab0.redo_last_for_test());
    }
    if let Tab::FileDiff(tab1) = &app.tabs[1].kind {
        assert_eq!(tab1.pane_text_for_test(0).as_deref(), Some("alpha edited\n"));
    }

    // Interleaved edits across Tab 0 pane B and Tab 1 pane A undo in exact chronological order.
    if let Tab::FileDiff(tab0) = &mut app.tabs[0].kind {
        assert!(tab0.edit_pane_for_test(1, "beta edited\n"));
    }
    if let Tab::FileDiff(tab1) = &mut app.tabs[1].kind {
        assert!(tab1.edit_pane_for_test(0, "alpha edited 2\n"));
    }
    if let Tab::FileDiff(tab0) = &mut app.tabs[0].kind {
        assert!(tab0.undo_last_for_test());
        assert_eq!(tab0.pane_text_for_test(0).as_deref(), Some("alpha edited\n"));
        assert_eq!(tab0.pane_text_for_test(1).as_deref(), Some("beta edited\n"));
        assert!(tab0.undo_last_for_test());
        assert_eq!(tab0.pane_text_for_test(1).as_deref(), Some("beta\n"));
    }

    // Saving in Tab 0 marks Tab 1 clean and updates DiskStamp so saving again in Tab 1 has no conflict.
    if let Tab::FileDiff(tab0) = &mut app.tabs[0].kind {
        assert!(tab0.save_all());
    }
    assert!(!app.tabs[0].kind.has_unsaved());
    assert!(!app.tabs[1].kind.has_unsaved());
    assert_eq!(std::fs::read_to_string(&file_a).unwrap(), "alpha edited\n");

    if let Tab::FileDiff(tab1) = &mut app.tabs[1].kind {
        assert!(tab1.edit_pane_for_test(0, "alpha from tab1\n"));
        assert!(tab1.save_all());
        assert!(!tab1.has_modal_open());
    }
    assert_eq!(std::fs::read_to_string(&file_a).unwrap(), "alpha from tab1\n");

    // External disk change + Reload in Tab 0 refreshes Tab 1 in place.
    std::fs::write(&file_a, "reloaded from disk\n").unwrap();
    if let Tab::FileDiff(tab0) = &mut app.tabs[0].kind {
        tab0.reload_files_for_test(&ctx);
    }
    wait_tab_loaded_in_app(&ctx, &mut app, 0);
    // Run one frame on Tab 1 so sync_shared_panes runs.
    app.active = 1;
    let _ = ctx.run(egui::RawInput::default(), |ctx| app.update_ui(ctx));
    if let Tab::FileDiff(tab1) = &app.tabs[1].kind {
        assert_eq!(
            tab1.pane_text_for_test(0).as_deref(),
            Some("reloaded from disk\n")
        );
    }
}

#[test]
fn shared_buffer_live_mirrors_markdown_tab_and_close_prompts_only_on_last_editable_tab() {
    let dir = tempfile::tempdir().unwrap();
    let md_file = dir.path().join("notes.md");
    let other_b = dir.path().join("b.md");
    let other_c = dir.path().join("c.md");
    std::fs::write(&md_file, "# Original\n").unwrap();
    std::fs::write(&other_b, "# B\n").unwrap();
    std::fs::write(&other_c, "# C\n").unwrap();

    let ctx = egui::Context::default();
    let mut app = ContraApp::new(
        &ctx,
        LaunchTarget::Markdown {
            path: md_file.clone(),
        },
        test_loaded_settings(),
        1.0,
    );
    // Tab 0: MarkdownViewTab opened FIRST.
    wait_tab_loaded_in_app(&ctx, &mut app, 0);

    // Tab 1 and Tab 2: two FileDiffTabs opening the same markdown file.
    app.open_target_with_prefetch(
        &ctx,
        LaunchTarget::Files {
            paths: vec![md_file.clone(), other_b.clone()],
            labels: Vec::new(),
            output: None,
        },
        PrefetchedTargetWork::None,
    );
    wait_tab_loaded_in_app(&ctx, &mut app, 1);

    app.open_target_with_prefetch(
        &ctx,
        LaunchTarget::Files {
            paths: vec![md_file.clone(), other_c.clone()],
            labels: Vec::new(),
            output: None,
        },
        PrefetchedTargetWork::None,
    );
    wait_tab_loaded_in_app(&ctx, &mut app, 2);

    // Editing in Tab 1 updates Tab 0 (MarkdownViewTab) live without saving to disk.
    if let Tab::FileDiff(tab1) = &mut app.tabs[1].kind {
        assert!(tab1.edit_pane_for_test(0, "# Live Unsaved Edit\n"));
    }
    app.active = 0;
    let _ = ctx.run(egui::RawInput::default(), |ctx| app.update_ui(ctx));
    if let Tab::MarkdownView(md_tab) = &app.tabs[0].kind {
        assert_eq!(md_tab.content_for_test(), "# Live Unsaved Edit\n");
    } else {
        panic!("expected MarkdownView tab");
    }

    // Pressing Reload in MarkdownViewTab while dirty prompts confirmation instead of clobbering.
    if let Tab::MarkdownView(md_tab) = &mut app.tabs[0].kind {
        md_tab.request_reload(&ctx);
        assert!(md_tab.has_modal_open());
    }
    // Cancel the modal with Escape.
    let _ = ctx.run(
        egui::RawInput {
            events: vec![key_press_event(Key::Escape, Modifiers::NONE)],
            ..Default::default()
        },
        |ctx| app.update_ui(ctx),
    );
    assert!(!app.tabs[0].kind.has_modal_open());

    // Closing Tab 1 closes immediately without prompting because Tab 2 is still editable on the same buffer.
    app.request_close_tab(&ctx, 1);
    assert!(app.pending_close_id.is_none());
    assert_eq!(app.tabs.len(), 2);

    // Closing Tab 1 (formerly Tab 2) MUST prompt even though Tab 0 (MarkdownViewTab) still displays the file,
    // because Tab 1 is the last editable tab holding the dirty buffer.
    let last_diff_id = app.tabs[1].id;
    app.request_close_tab(&ctx, 1);
    assert_eq!(app.pending_close_id, Some(last_diff_id));

    // Discarding the last editable tab evicts the discarded buffer and reloads the MarkdownViewTab from disk.
    app.pending_close_id = None;
    app.force_close_tab(&ctx, 1);
    assert_eq!(app.tabs.len(), 1);
    wait_tab_loaded_in_app(&ctx, &mut app, 0);
    if let Tab::MarkdownView(md_tab) = &app.tabs[0].kind {
        assert_eq!(md_tab.content_for_test(), "# Original\n");
    } else {
        panic!("expected MarkdownView tab");
    }
}

#[test]
fn save_as_detaches_cleanly_same_pane_shares_and_output_mode_stays_isolated() {
    let dir = tempfile::tempdir().unwrap();
    let file_a = dir.path().join("a.txt");
    let file_b = dir.path().join("b.txt");
    let file_d = dir.path().join("d.txt");
    let file_e = dir.path().join("e.txt");
    let file_out = dir.path().join("out.txt");
    std::fs::write(&file_a, "orig A\n").unwrap();
    std::fs::write(&file_b, "orig B\n").unwrap();
    std::fs::write(&file_e, "orig E\n").unwrap();

    let ctx = egui::Context::default();
    let mut app = ContraApp::new(
        &ctx,
        LaunchTarget::Files {
            paths: vec![file_a.clone(), file_b.clone()],
            labels: Vec::new(),
            output: None,
        },
        test_loaded_settings(),
        1.0,
    );
    wait_tab_loaded_in_app(&ctx, &mut app, 0);

    // Tab 1: A vs A (same file in both panes of one tab).
    app.open_target_with_prefetch(
        &ctx,
        LaunchTarget::Files {
            paths: vec![file_a.clone(), file_a.clone()],
            labels: Vec::new(),
            output: None,
        },
        PrefetchedTargetWork::None,
    );
    wait_tab_loaded_in_app(&ctx, &mut app, 1);

    // Tab 2: E vs B so we can test Save As targeting an already-open file E.
    app.open_target_with_prefetch(
        &ctx,
        LaunchTarget::Files {
            paths: vec![file_e.clone(), file_b.clone()],
            labels: Vec::new(),
            output: None,
        },
        PrefetchedTargetWork::None,
    );
    wait_tab_loaded_in_app(&ctx, &mut app, 2);

    // Tab 3: `--output` mode on A -> out.txt must NOT share Tab 0's buffer for B.
    app.open_target_with_prefetch(
        &ctx,
        LaunchTarget::Files {
            paths: vec![file_a.clone(), file_b.clone()],
            labels: Vec::new(),
            output: Some(file_out.clone()),
        },
        PrefetchedTargetWork::None,
    );
    wait_tab_loaded_in_app(&ctx, &mut app, 3);

    // Both panes of Tab 1 share the same buffer as Tab 0 pane 0.
    // In 2-way `--output` mode (Tab 3), pane 1 saves to `out.txt` so it must stay isolated from Tab 0 pane 1,
    // while pane 0 (normal `file_a`) still shares with Tab 0 pane 0.
    let (d0_a, d0_b, d1_left, d1_right, d3_left, d3_out_right) = match (
        &app.tabs[0].kind,
        &app.tabs[1].kind,
        &app.tabs[3].kind,
    ) {
        (Tab::FileDiff(t0), Tab::FileDiff(t1), Tab::FileDiff(t3)) => (
            t0.pane_doc_id_for_test(0),
            t0.pane_doc_id_for_test(1),
            t1.pane_doc_id_for_test(0),
            t1.pane_doc_id_for_test(1),
            t3.pane_doc_id_for_test(0),
            t3.pane_doc_id_for_test(1),
        ),
        _ => panic!("expected FileDiff tabs"),
    };
    assert_eq!(d0_a, d1_left);
    assert_eq!(d1_left, d1_right);
    assert_eq!(d0_a, d3_left);
    assert_ne!(d0_b, d3_out_right);

    // Edit A in Tab 0, then Save As -> D in Tab 1 pane 0.
    // Tab 0 must remain dirty on A while Tab 1 pane 0 rebinds cleanly to D.
    if let Tab::FileDiff(tab0) = &mut app.tabs[0].kind {
        assert!(tab0.edit_pane_for_test(0, "unsaved A\n"));
    }
    if let Tab::FileDiff(tab1) = &mut app.tabs[1].kind {
        tab1.apply_save_as_for_test(0, file_d.clone());
    }
    assert_eq!(std::fs::read_to_string(&file_d).unwrap(), "unsaved A\n");
    assert!(app.tabs[0].kind.has_unsaved());
    if let Tab::FileDiff(tab0) = &app.tabs[0].kind {
        assert_eq!(tab0.pane_text_for_test(0).as_deref(), Some("unsaved A\n"));
    }

    // Now Save As -> E (already open in Tab 2): Tab 2 must see the newly saved content immediately.
    if let Tab::FileDiff(tab1) = &mut app.tabs[1].kind {
        tab1.apply_save_as_for_test(0, file_e.clone());
    }
    assert_eq!(std::fs::read_to_string(&file_e).unwrap(), "unsaved A\n");
    app.active = 2;
    let _ = ctx.run(egui::RawInput::default(), |ctx| app.update_ui(ctx));
    if let Tab::FileDiff(tab2) = &app.tabs[2].kind {
        assert_eq!(tab2.pane_text_for_test(0).as_deref(), Some("unsaved A\n"));
    }
}

#[test]
fn save_as_on_last_editable_tab_reloads_markdown_preview_and_evicts_orphaned_dirty_buffer() {
    let dir = tempfile::tempdir().unwrap();
    let md_file = dir.path().join("doc.md");
    let other_file = dir.path().join("other.md");
    let copy_file = dir.path().join("copy.md");
    std::fs::write(&md_file, "# Disk Version\n").unwrap();
    std::fs::write(&other_file, "# Other\n").unwrap();

    let ctx = egui::Context::default();
    let mut app = ContraApp::new(
        &ctx,
        LaunchTarget::Files {
            paths: vec![md_file.clone(), other_file.clone()],
            labels: Vec::new(),
            output: None,
        },
        test_loaded_settings(),
        1.0,
    );
    wait_tab_loaded_in_app(&ctx, &mut app, 0);

    app.open_target_with_prefetch(
        &ctx,
        LaunchTarget::Markdown {
            path: md_file.clone(),
        },
        PrefetchedTargetWork::None,
    );
    wait_tab_loaded_in_app(&ctx, &mut app, 1);

    // Dirty doc.md in the only editable tab, then verify Markdown preview mirrors it.
    if let Tab::FileDiff(tab0) = &mut app.tabs[0].kind {
        assert!(tab0.edit_pane_for_test(0, "# Unsaved Draft\n"));
    }
    app.active = 1;
    let _ = ctx.run(egui::RawInput::default(), |ctx| app.update_ui(ctx));
    if let Tab::MarkdownView(md) = &app.tabs[1].kind {
        assert_eq!(md.content_for_test(), "# Unsaved Draft\n");
    }

    // Save As -> copy.md detaches the last editable tab from doc.md; running a frame
    // must evict the orphaned dirty buffer and reload MarkdownViewTab from disk.
    app.active = 0;
    if let Tab::FileDiff(tab0) = &mut app.tabs[0].kind {
        tab0.apply_save_as_for_test(0, copy_file.clone());
    }
    let _ = ctx.run(egui::RawInput::default(), |ctx| app.update_ui(ctx));
    wait_tab_loaded_in_app(&ctx, &mut app, 1);
    if let Tab::MarkdownView(md) = &app.tabs[1].kind {
        assert_eq!(md.content_for_test(), "# Disk Version\n");
    } else {
        panic!("expected MarkdownView tab");
    }
}

#[test]
fn typing_coalesces_in_same_file_diff_panes_and_breaks_when_switching_panes() {
    let dir = tempfile::tempdir().unwrap();
    let file_a = dir.path().join("same.txt");
    std::fs::write(&file_a, "base\n").unwrap();

    let ctx = egui::Context::default();
    let mut app = ContraApp::new(
        &ctx,
        LaunchTarget::Files {
            paths: vec![file_a.clone(), file_a.clone()],
            labels: Vec::new(),
            output: None,
        },
        test_loaded_settings(),
        1.0,
    );
    wait_tab_loaded_in_app(&ctx, &mut app, 0);

    // Default focus in a 2-way diff is pane 1; type "abc" into pane 1 across separate frames,
    // then switch focus to pane 0 (sharing the same buffer, cursor still at 0:0) and type "xy".
    for ch in ["a", "b", "c"] {
        let _ = ctx.run(
            egui::RawInput {
                events: vec![egui::Event::Text(ch.into())],
                ..Default::default()
            },
            |ctx| app.update_ui(ctx),
        );
    }
    if let Tab::FileDiff(tab) = &mut app.tabs[0].kind {
        assert_eq!(tab.pane_text_for_test(0).as_deref(), Some("abcbase\n"));
        assert_eq!(tab.pane_text_for_test(1).as_deref(), Some("abcbase\n"));
        tab.set_focused_pane_for_test(0);
    }
    // Settle focus onto pane 0, then type "xy" at pane 0's cursor (line 0, col 0).
    let _ = ctx.run(egui::RawInput::default(), |ctx| app.update_ui(ctx));
    for ch in ["x", "y"] {
        let _ = ctx.run(
            egui::RawInput {
                events: vec![egui::Event::Text(ch.into())],
                ..Default::default()
            },
            |ctx| app.update_ui(ctx),
        );
    }
    if let Tab::FileDiff(tab) = &mut app.tabs[0].kind {
        assert_eq!(tab.pane_text_for_test(0).as_deref(), Some("xyabcbase\n"));
        assert_eq!(tab.pane_text_for_test(1).as_deref(), Some("xyabcbase\n"));
        // First undo reverts only pane 0's coalesced "xy" (coalescing broke across panes).
        assert!(tab.undo_last_for_test());
        assert_eq!(tab.pane_text_for_test(0).as_deref(), Some("abcbase\n"));
        // Second undo reverts pane 1's coalesced "abc" in a single step.
        assert!(tab.undo_last_for_test());
        assert_eq!(tab.pane_text_for_test(0).as_deref(), Some("base\n"));
    } else {
        panic!("expected FileDiff tab");
    }
}

#[test]
fn detached_reattach_and_sibling_close_on_same_frame_preserves_shared_dirty_buffer() {
    let dir = tempfile::tempdir().unwrap();
    let file_a = dir.path().join("a.txt");
    let file_b = dir.path().join("b.txt");
    let file_c = dir.path().join("c.txt");
    std::fs::write(&file_a, "shared\n").unwrap();
    std::fs::write(&file_b, "b\n").unwrap();
    std::fs::write(&file_c, "c\n").unwrap();

    let mut h = ImmediateViewportHarness::new(
        LaunchTarget::Files {
            paths: vec![file_a.clone(), file_b.clone()],
            labels: Vec::new(),
            output: None,
        },
        2,
        false,
    );
    h.wait_for_file_diff_loaded(0);

    h.app.open_target_with_prefetch(
        &h.ctx,
        LaunchTarget::Files {
            paths: vec![file_a.clone(), file_c.clone()],
            labels: Vec::new(),
            output: None,
        },
        PrefetchedTargetWork::None,
    );
    h.wait_for_file_diff_loaded(2);

    // Edit shared file A, then detach BOTH diff tabs (Tab 0 -> vp0, Tab 1 -> vp1),
    // leaving the launcher tab in the main window.
    if let Tab::FileDiff(tab0) = &mut h.app.tabs[0].kind {
        assert!(tab0.edit_pane_for_test(0, "shared dirty\n"));
    }
    h.app.detach_tab(&h.ctx, 0);
    h.app.detach_tab(&h.ctx, 1);
    let vp0 = h.app.detached[0].viewport_id;
    let vp1 = h.app.detached[1].viewport_id;
    h.frame(vec![]);
    assert_eq!(h.app.detached.len(), 2);

    // Same frame: vp0 requests OS close (reattaches to main) while vp1 presses Ctrl+W (closes).
    // vp1 must close without prompting and the shared dirty buffer must remain registered for vp0.
    h.state.borrow_mut().pending_close.insert(vp0);
    h.queue_child_events(vp1, vec![key_press_event(Key::W, Modifiers::COMMAND)]);
    h.frame(vec![]);
    assert!(h.app.detached.is_empty());
    assert!(h.app.tabs.iter().any(|t| t.kind.has_unsaved()));
    assert!(
        h.app.buffer_registry.get_by_path(&file_a).is_some(),
        "shared buffer must remain registered while the reattached tab still owns it"
    );
}

#[test]
fn detached_tab_close_skips_prompt_when_another_tab_holds_shared_dirty_buffer() {
    let dir = tempfile::tempdir().unwrap();
    let file_a = dir.path().join("a.txt");
    let file_b = dir.path().join("b.txt");
    let file_c = dir.path().join("c.txt");
    std::fs::write(&file_a, "shared\n").unwrap();
    std::fs::write(&file_b, "b\n").unwrap();
    std::fs::write(&file_c, "c\n").unwrap();

    let mut h = ImmediateViewportHarness::new(
        LaunchTarget::Files {
            paths: vec![file_a.clone(), file_b.clone()],
            labels: Vec::new(),
            output: None,
        },
        1,
        false,
    );
    h.wait_for_file_diff_loaded(0);

    h.app.open_target_with_prefetch(
        &h.ctx,
        LaunchTarget::Files {
            paths: vec![file_a.clone(), file_c.clone()],
            labels: Vec::new(),
            output: None,
        },
        PrefetchedTargetWork::None,
    );
    h.wait_for_file_diff_loaded(1);

    // Edit shared file A, then detach Tab 1.
    if let Tab::FileDiff(tab0) = &mut h.app.tabs[0].kind {
        assert!(tab0.edit_pane_for_test(0, "shared dirty\n"));
    }
    h.app.detach_tab(&h.ctx, 1);
    let vp_id = h.app.detached[0].viewport_id;
    h.frame(vec![]);
    assert_eq!(h.app.detached.len(), 1);
    assert!(h.app.detached[0].entry.kind.has_unsaved());

    // Pressing Ctrl+W in the detached window must close it immediately without prompting
    // because Tab 0 in the main window still holds the shared dirty buffer.
    h.queue_child_events(vp_id, vec![key_press_event(Key::W, Modifiers::COMMAND)]);
    h.frame(vec![]);
    assert!(h.app.detached.is_empty());
    assert!(h.app.tabs[0].kind.has_unsaved());
    if let Tab::FileDiff(tab0) = &h.app.tabs[0].kind {
        assert_eq!(tab0.pane_text_for_test(0).as_deref(), Some("shared dirty\n"));
    }
}

#[test]
fn inactive_tab_read_only_to_writable_reload_handles_close_and_save_all_quit() {
    let dir = tempfile::tempdir().unwrap();
    let file_a = dir.path().join("a.txt");
    let file_b = dir.path().join("b.txt");
    let file_c = dir.path().join("c.txt");
    // Start with invalid UTF-8 so both tabs load `a.txt` as `file_read_only = true`.
    std::fs::write(&file_a, b"bad\xffutf8\n").unwrap();
    std::fs::write(&file_b, "b\n").unwrap();
    std::fs::write(&file_c, "c\n").unwrap();

    let ctx = egui::Context::default();
    let mut app = ContraApp::new(
        &ctx,
        LaunchTarget::Files {
            paths: vec![file_a.clone(), file_b.clone()],
            labels: Vec::new(),
            output: None,
        },
        test_loaded_settings(),
        1.0,
    );
    wait_tab_loaded_in_app(&ctx, &mut app, 0);

    app.open_target_with_prefetch(
        &ctx,
        LaunchTarget::Files {
            paths: vec![file_a.clone(), file_c.clone()],
            labels: Vec::new(),
            output: None,
        },
        PrefetchedTargetWork::None,
    );
    wait_tab_loaded_in_app(&ctx, &mut app, 1);

    // Fix `a.txt` on disk to valid UTF-8 and reload ONLY in Tab 1 (leaving Tab 0 inactive).
    std::fs::write(&file_a, "valid utf8\n").unwrap();
    if let Tab::FileDiff(tab1) = &mut app.tabs[1].kind {
        tab1.reload_files_for_test(&ctx);
    }
    wait_tab_loaded_in_app(&ctx, &mut app, 1);
    if let Tab::FileDiff(tab1) = &mut app.tabs[1].kind {
        assert!(tab1.edit_pane_for_test(0, "valid edited\n"));
    }

    // Closing Tab 1 must NOT prompt because inactive Tab 0 is now live-editable on `a.txt`.
    app.request_close_tab(&ctx, 1);
    assert!(app.pending_close_id.is_none());
    assert_eq!(app.tabs.len(), 1);
    assert!(
        app.buffer_registry.get_by_path(&file_a).is_some(),
        "shared buffer must remain registered while Tab 0 still holds it"
    );

    // Reopen Tab 1 (adopting dirty `a.txt`), keep Tab 0 inactive, and invoke Save All & Quit.
    // Tab 0's `save_all_skipping_docs` must sync shared read-only state and save cleanly.
    app.open_target_with_prefetch(
        &ctx,
        LaunchTarget::Files {
            paths: vec![file_a.clone(), file_c.clone()],
            labels: Vec::new(),
            output: None,
        },
        PrefetchedTargetWork::None,
    );
    wait_tab_loaded_in_app(&ctx, &mut app, 1);
    let mut conflicted = std::collections::HashSet::new();
    if let Tab::FileDiff(tab0) = &mut app.tabs[0].kind {
        assert!(tab0.save_all_skipping_docs(&mut conflicted));
    }
    assert_eq!(std::fs::read_to_string(&file_a).unwrap(), "valid edited\n");
    assert!(!app.tabs[0].kind.has_unsaved());
    assert!(!app.tabs[1].kind.has_unsaved());
}

#[test]
fn unconfirmed_reload_preserves_edits_made_in_another_tab_while_loading() {
    let dir = tempfile::tempdir().unwrap();
    let file_a = dir.path().join("a.txt");
    let file_b = dir.path().join("b.txt");
    let file_c = dir.path().join("c.txt");
    std::fs::write(&file_a, "v1\n").unwrap();
    std::fs::write(&file_b, "b\n").unwrap();
    std::fs::write(&file_c, "c\n").unwrap();

    let ctx = egui::Context::default();
    let mut app = ContraApp::new(
        &ctx,
        LaunchTarget::Files {
            paths: vec![file_a.clone(), file_b.clone()],
            labels: Vec::new(),
            output: None,
        },
        test_loaded_settings(),
        1.0,
    );
    wait_tab_loaded_in_app(&ctx, &mut app, 0);

    app.open_target_with_prefetch(
        &ctx,
        LaunchTarget::Files {
            paths: vec![file_a.clone(), file_c.clone()],
            labels: Vec::new(),
            output: None,
        },
        PrefetchedTargetWork::None,
    );
    wait_tab_loaded_in_app(&ctx, &mut app, 1);

    // Start an unconfirmed reload in Tab 0 while clean, then edit `a.txt` in Tab 1
    // before Tab 0 polls its loader result.
    std::fs::write(&file_a, "disk v2\n").unwrap();
    if let Tab::FileDiff(tab0) = &mut app.tabs[0].kind {
        tab0.request_reload_for_test(&ctx);
        assert!(tab0.is_loading());
    }
    if let Tab::FileDiff(tab1) = &mut app.tabs[1].kind {
        assert!(tab1.edit_pane_for_test(0, "unsaved from tab1\n"));
    }

    // Completing Tab 0's unconfirmed reload must NOT clobber Tab 1's unsaved edit.
    wait_tab_loaded_in_app(&ctx, &mut app, 0);
    if let Tab::FileDiff(tab0) = &app.tabs[0].kind {
        assert_eq!(
            tab0.pane_text_for_test(0).as_deref(),
            Some("unsaved from tab1\n")
        );
    }
    if let Tab::FileDiff(tab1) = &app.tabs[1].kind {
        assert_eq!(
            tab1.pane_text_for_test(0).as_deref(),
            Some("unsaved from tab1\n")
        );
    }
}

#[test]
fn save_as_over_dirty_open_file_prompts_and_protects_unsaved_edits() {
    let dir = tempfile::tempdir().unwrap();
    let file_a = dir.path().join("a.txt");
    let file_b = dir.path().join("b.txt");
    let file_c = dir.path().join("c.txt");
    std::fs::write(&file_a, "orig A\n").unwrap();
    std::fs::write(&file_b, "orig B\n").unwrap();
    std::fs::write(&file_c, "orig C\n").unwrap();

    let ctx = egui::Context::default();
    let mut app = ContraApp::new(
        &ctx,
        LaunchTarget::Files {
            paths: vec![file_a.clone(), file_c.clone()],
            labels: Vec::new(),
            output: None,
        },
        test_loaded_settings(),
        1.0,
    );
    wait_tab_loaded_in_app(&ctx, &mut app, 0);

    app.open_target_with_prefetch(
        &ctx,
        LaunchTarget::Files {
            paths: vec![file_b.clone(), file_c.clone()],
            labels: Vec::new(),
            output: None,
        },
        PrefetchedTargetWork::None,
    );
    wait_tab_loaded_in_app(&ctx, &mut app, 1);

    // Dirty `b.txt` in Tab 1.
    if let Tab::FileDiff(tab1) = &mut app.tabs[1].kind {
        assert!(tab1.edit_pane_for_test(0, "unsaved B\n"));
    }

    // Save As `a.txt` -> `b.txt` in Tab 0 must open a confirmation modal instead of clobbering.
    app.active = 0;
    if let Tab::FileDiff(tab0) = &mut app.tabs[0].kind {
        tab0.apply_save_as_for_test(0, file_b.clone());
        assert!(tab0.has_modal_open());
    }
    assert_eq!(std::fs::read_to_string(&file_b).unwrap(), "orig B\n");

    // Cancelling via Escape preserves Tab 1's unsaved edits.
    let _ = ctx.run(
        egui::RawInput {
            events: vec![key_press_event(Key::Escape, Modifiers::NONE)],
            ..Default::default()
        },
        |ctx| app.update_ui(ctx),
    );
    assert!(!app.tabs[0].kind.has_modal_open());
    if let Tab::FileDiff(tab1) = &app.tabs[1].kind {
        assert_eq!(tab1.pane_text_for_test(0).as_deref(), Some("unsaved B\n"));
        assert!(tab1.has_unsaved_changes());
    }

    // Re-trigger Save As and click Overwrite to confirm replacing `b.txt`.
    if let Tab::FileDiff(tab0) = &mut app.tabs[0].kind {
        tab0.apply_save_as_for_test(0, file_b.clone());
    }
    let out = ctx.run(egui::RawInput::default(), |ctx| app.update_ui(ctx));
    let overwrite_pos = find_label_center(&out.shapes, "Overwrite")
        .expect("SaveAsOverwriteDirty modal should render Overwrite button");
    let _ = ctx.run(
        egui::RawInput {
            events: vec![
                egui::Event::PointerMoved(overwrite_pos),
                egui::Event::PointerButton {
                    pos: overwrite_pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos: overwrite_pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: Modifiers::NONE,
                },
            ],
            ..Default::default()
        },
        |ctx| app.update_ui(ctx),
    );
    assert_eq!(std::fs::read_to_string(&file_b).unwrap(), "orig A\n");
    app.active = 1;
    let _ = ctx.run(egui::RawInput::default(), |ctx| app.update_ui(ctx));
    if let Tab::FileDiff(tab1) = &app.tabs[1].kind {
        assert_eq!(tab1.pane_text_for_test(0).as_deref(), Some("orig A\n"));
        assert!(!tab1.has_unsaved_changes());
    }
}

#[test]
fn stale_modals_dedup_save_conflict_and_closed_deferred_tabs_share_dirty_buffer() {
    let dir = tempfile::tempdir().unwrap();
    let file_a = dir.path().join("a.txt");
    let file_b = dir.path().join("b.txt");
    let file_c = dir.path().join("c.txt");
    std::fs::write(&file_a, "v1\n").unwrap();
    std::fs::write(&file_b, "b\n").unwrap();
    std::fs::write(&file_c, "c\n").unwrap();

    let ctx = egui::Context::default();
    let mut app = ContraApp::new(
        &ctx,
        LaunchTarget::Files {
            paths: vec![file_a.clone(), file_b.clone()],
            labels: Vec::new(),
            output: None,
        },
        test_loaded_settings(),
        1.0,
    );
    wait_tab_loaded_in_app(&ctx, &mut app, 0);

    app.open_target_with_prefetch(
        &ctx,
        LaunchTarget::Files {
            paths: vec![file_a.clone(), file_c.clone()],
            labels: Vec::new(),
            output: None,
        },
        PrefetchedTargetWork::None,
    );
    wait_tab_loaded_in_app(&ctx, &mut app, 1);

    // Dirty shared file A and modify it externally on disk to create a SaveConflict.
    if let Tab::FileDiff(tab0) = &mut app.tabs[0].kind {
        assert!(tab0.edit_pane_for_test(0, "local edit\n"));
    }
    std::fs::write(&file_a, "external change on disk\n").unwrap();

    // Multi-tab Save All must open SaveConflict ONLY on Tab 0, NOT duplicate on Tab 1.
    let mut conflicted = std::collections::HashSet::new();
    if let Tab::FileDiff(tab0) = &mut app.tabs[0].kind {
        assert!(!tab0.save_all_skipping_docs(&mut conflicted));
        assert!(tab0.has_modal_open());
    }
    if let Tab::FileDiff(tab1) = &mut app.tabs[1].kind {
        assert!(!tab1.save_all_skipping_docs(&mut conflicted));
        assert!(!tab1.has_modal_open());
    }

    // If Tab 1 resolves the conflict by reloading from disk, Tab 0's stale SaveConflict
    // modal must auto-dismiss on its next frame without touching the buffer.
    if let Tab::FileDiff(tab1) = &mut app.tabs[1].kind {
        tab1.reload_files_for_test(&ctx);
    }
    wait_tab_loaded_in_app(&ctx, &mut app, 1);
    app.active = 0;
    let _ = ctx.run(egui::RawInput::default(), |ctx| app.update_ui(ctx));
    assert!(!app.tabs[0].kind.has_modal_open());

    // Dirty A again, open Reload confirmation modal on Tab 0, then save from Tab 1:
    // Tab 0's stale Reload confirmation modal must auto-dismiss too.
    if let Tab::FileDiff(tab0) = &mut app.tabs[0].kind {
        assert!(tab0.edit_pane_for_test(0, "edit before reload modal\n"));
        tab0.request_reload_for_test(&ctx);
        assert!(tab0.has_modal_open());
    }
    if let Tab::FileDiff(tab1) = &mut app.tabs[1].kind {
        assert!(tab1.save_all());
    }
    app.active = 0;
    let _ = ctx.run(egui::RawInput::default(), |ctx| app.update_ui(ctx));
    assert!(!app.tabs[0].kind.has_modal_open());

    // Dirty A again, close Tab 1 (no prompt), then restore Tab 1 (Shift+Ctrl+T) and
    // materialize a DeferredFileDiff: both must adopt Tab 0's live dirty buffer.
    if let Tab::FileDiff(tab0) = &mut app.tabs[0].kind {
        assert!(tab0.edit_pane_for_test(0, "live before close-restore\n"));
    }
    app.request_close_tab(&ctx, 1);
    assert_eq!(app.tabs.len(), 1);
    app.restore_closed_tab(&ctx, true);
    wait_tab_loaded_in_app(&ctx, &mut app, 1);
    if let Tab::FileDiff(tab1) = &app.tabs[1].kind {
        assert_eq!(
            tab1.pane_text_for_test(0).as_deref(),
            Some("live before close-restore\n")
        );
    }

    // Background DeferredFileDiff materialized later also adopts the live dirty buffer.
    app.open_dir_action_with_activation(
        &ctx,
        DirOpenAction {
            rel_path: PathBuf::from("a.txt"),
            left: Some(file_a.clone()),
            right: Some(file_b.clone()),
            left_root: Some(dir.path().to_path_buf()),
            right_root: Some(dir.path().to_path_buf()),
        },
        false,
    );
    let deferred_idx = app.tabs.len() - 1;
    assert!(matches!(app.tabs[deferred_idx].kind, Tab::DeferredFileDiff(_)));
    app.active = deferred_idx;
    wait_tab_loaded_in_app(&ctx, &mut app, deferred_idx);
    if let Tab::FileDiff(tab_def) = &app.tabs[deferred_idx].kind {
        assert_eq!(
            tab_def.pane_text_for_test(0).as_deref(),
            Some("live before close-restore\n")
        );
    } else {
        panic!("expected materialized FileDiff tab");
    }
}

#[test]
fn git_log_open_repo_replaces_same_tab_with_repo_top() {
    let ws = tempfile::tempdir().unwrap();
    let ws_canon = crate::git_vcs::normalize_canonical_path(
        ws.path()
            .canonicalize()
            .unwrap_or_else(|_| ws.path().to_path_buf()),
    );
    std::fs::create_dir(ws.path().join(".repo")).unwrap();
    let project = ws.path().join("frameworks").join("support");
    std::fs::create_dir_all(&project).unwrap();
    let run_git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .env("LC_ALL", "C")
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .current_dir(&project)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run_git(&["init", "-q"]);
    std::fs::write(project.join("a.txt"), "hello\n").unwrap();
    run_git(&["add", "."]);
    run_git(&["commit", "-q", "-m", "initial commit"]);

    let ctx = egui::Context::default();
    let mut app = ContraApp::new(
        &ctx,
        LaunchTarget::GitLog {
            repo_root: project.clone(),
            subdir: None,
        },
        test_loaded_settings(),
        1.0,
    );
    let orig_tab_id = app.tabs[0].id;
    let orig_tab_order = app.tab_order.clone();

    let pump = |app: &mut ContraApp, events: Vec<egui::Event>| {
        ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1000.0, 700.0),
                )),
                events,
                ..Default::default()
            },
            |ctx| app.update_ui(ctx),
        )
    };

    // Wait until both `[Open repo]` (Meta) and `initial commit` (CommitsBatch) have
    // loaded so default selection is settled on row 1 (commit) before ArrowUp.
    let expected_row = format!("[Open repo]  {}", ws_canon.display());
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut loaded = false;
    while Instant::now() < deadline {
        let out = pump(&mut app, Vec::new());
        let texts = crate::status_ui::collect_rendered_text_rects(&out.shapes);
        let has_open_repo = texts.iter().any(|(t, _)| t == &expected_row);
        let has_commit = texts.iter().any(|(t, _)| t.contains("initial commit"));
        if has_open_repo && has_commit {
            loaded = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(loaded, "expected {expected_row:?} and initial commit in GitLog tab");
    assert!(matches!(app.tabs[0].kind, Tab::GitLog(_)));

    // Settle focus lock, then ArrowUp moves from the default-selected commit row to
    // row 0 ([Open repo]), and Enter replaces the same tab in-place with RepoTop.
    let _ = pump(&mut app, Vec::new());
    let _ = pump(
        &mut app,
        vec![egui::Event::Key {
            key: Key::ArrowUp,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        }],
    );
    let _ = pump(
        &mut app,
        vec![egui::Event::Key {
            key: Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        }],
    );

    assert_eq!(app.tabs.len(), 1);
    assert_eq!(app.active, 0);
    assert_eq!(app.tabs[0].id, orig_tab_id);
    assert_eq!(app.tab_order, orig_tab_order);
    app.debug_assert_tab_order_invariant();
    assert_eq!(app.tabs[0].window_title, window_title_for_dir(&ws_canon));
    assert!(app.tabs[0].fixed_window_title);
    match &app.tabs[0].kind {
        Tab::RepoTop(repo_tab) => assert_eq!(repo_tab.repo_top(), ws_canon.as_path()),
        other => panic!("expected Tab::RepoTop after activating [Open repo], got {}", other.title()),
    }
    // Opening the repo records it at the front of recent git/repo dirs.
    assert_eq!(
        app.settings.recent_git_repo_dirs.first().map(String::as_str),
        Some(ws_canon.to_string_lossy().as_ref())
    );
    // Subsequent frame renders cleanly as RepoTop without panicking.
    let _ = pump(&mut app, Vec::new());
}

#[test]
fn detached_git_log_open_repo_replaces_same_detached_tab_even_with_same_window_title() {
    // Co-locate `.git` and `.repo` in the same directory so `window_title` stays
    // identical before and after switching from GitLog to RepoTop, verifying that
    // detached windows detect the tab-kind title change and update cleanly.
    let ws = tempfile::tempdir().unwrap();
    let ws_canon = crate::git_vcs::normalize_canonical_path(
        ws.path()
            .canonicalize()
            .unwrap_or_else(|_| ws.path().to_path_buf()),
    );
    std::fs::create_dir(ws.path().join(".repo")).unwrap();
    let run_git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .env("LC_ALL", "C")
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .current_dir(ws.path())
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run_git(&["init", "-q"]);
    std::fs::write(ws.path().join("a.txt"), "hello\n").unwrap();
    run_git(&["add", "."]);
    run_git(&["commit", "-q", "-m", "initial commit"]);

    let mut h = ImmediateViewportHarness::new(
        LaunchTarget::GitLog {
            repo_root: ws_canon.clone(),
            subdir: None,
        },
        2,
        false,
    );
    let detached_tab_id = h.app.tabs[0].id;
    h.app.detach_tab(&h.ctx, 0);
    assert_eq!(h.app.detached.len(), 1);
    let vp_id = h.app.detached[0].viewport_id;
    let title_before = h.app.detached[0].entry.window_title.clone();
    let tab_title_before = h.app.detached[0].entry.kind.title();
    assert!(tab_title_before.starts_with("log: "));

    // Wait until both `[Open repo]` (Meta) and `initial commit` (CommitsBatch) have
    // loaded inside the detached viewport so default selection is settled on row 1.
    let expected_row = format!("[Open repo]  {}", ws_canon.display());
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut loaded = false;
    while Instant::now() < deadline {
        h.frame(vec![]);
        let found = h
            .state
            .borrow()
            .outputs
            .get(&vp_id)
            .is_some_and(|child_out| {
                let texts = crate::status_ui::collect_rendered_text_rects(&child_out.shapes);
                texts.iter().any(|(t, _)| t == &expected_row)
                    && texts.iter().any(|(t, _)| t.contains("initial commit"))
            });
        if found {
            loaded = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        loaded,
        "expected {expected_row:?} and initial commit in detached GitLog viewport"
    );

    // Settle focus lock, press ArrowUp to select [Open repo], then Enter to switch in-place.
    h.frame(vec![]);
    h.queue_child_events(vp_id, vec![key_press_event(Key::ArrowUp, Modifiers::NONE)]);
    h.frame(vec![]);
    // `ws_canon` is already at the front of `recent_git_repo_dirs` (recorded on launch),
    // so the root repaint on Enter proves `show_detached_windows` noticed the tab-kind
    // title change even when `window_title` remained identical.
    assert_eq!(
        h.app.settings.recent_git_repo_dirs.first().map(String::as_str),
        Some(ws_canon.to_string_lossy().as_ref())
    );
    h.queue_child_events(vp_id, vec![key_press_event(Key::Enter, Modifiers::NONE)]);
    let enter_out = h.frame(vec![]);
    assert_eq!(
        enter_out.viewport_output[&egui::ViewportId::ROOT].repaint_delay,
        Duration::ZERO,
        "detached tab kind change must schedule an immediate root repaint even with identical window_title"
    );

    assert_eq!(h.app.detached.len(), 1);
    assert_eq!(h.app.detached[0].entry.id, detached_tab_id);
    assert_eq!(h.app.detached[0].entry.window_title, title_before);
    assert!(h.app.detached[0].entry.kind.title().starts_with("repo: "));
    assert_ne!(h.app.detached[0].entry.kind.title(), tab_title_before);
    match &h.app.detached[0].entry.kind {
        Tab::RepoTop(repo_tab) => assert_eq!(repo_tab.repo_top(), ws_canon.as_path()),
        other => panic!("expected detached Tab::RepoTop, got {}", other.title()),
    }
    h.app.debug_assert_tab_order_invariant();
    // Subsequent frame renders cleanly as RepoTop inside the detached viewport.
    h.frame(vec![]);
}



