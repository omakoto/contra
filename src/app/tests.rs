use std::path::Path;
use std::sync::Arc;

use crate::git_vcs::{repo_relative_path, GitDiffRequest, GitEntry, GitSide, GitStatusKind};
use crate::normalize_path;

use super::launch::format_window_title;
use super::launcher::LauncherMode;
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
    let loaded = LoadedSettings {
        settings: Settings::default(),
        load_failed: false,
    };
    let mut app = ContraApp::new(&ctx, LaunchTarget::Empty, loaded, 1.0);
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
        LoadedSettings {
            settings: Settings::default(),
            load_failed: false,
        },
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
    let loaded = LoadedSettings {
        settings: Settings::default(),
        load_failed: false,
    };
    let mut app = ContraApp::new(
        &ctx,
        LaunchTarget::Files {
            paths: vec![left_path, right_path],
            labels: Vec::new(),
            output: None,
        },
        loaded,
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

fn find_label_center(shapes: &[egui::epaint::ClippedShape], label: &str) -> Option<egui::Pos2> {
    fn visit(shape: &egui::epaint::Shape, label: &str) -> Option<egui::Pos2> {
        match shape {
            egui::epaint::Shape::Text(ts) if ts.galley.text() == label => {
                Some(ts.galley.rect.translate(ts.pos.to_vec2()).center())
            }
            egui::epaint::Shape::Vec(list) => list.iter().find_map(|s| visit(s, label)),
            _ => None,
        }
    }
    shapes.iter().find_map(|cs| visit(&cs.shape, label))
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
    let loaded = LoadedSettings {
        settings: Settings::default(),
        load_failed: false,
    };
    let mut app = ContraApp::new(
        &ctx,
        LaunchTarget::Files {
            paths: vec![left_path, right_path],
            labels: vec![],
            output: None,
        },
        loaded,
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
    assert_ne!(app.font_generation, gen_before);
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
    let _ = ctx.run(egui::RawInput::default(), |ctx| {
        egui::CentralPanel::default().show(ctx, |ui| {
            let _ = show_launcher(ui, &mut state, true);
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
                    submitted = show_launcher(ui, &mut state, true);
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
                submitted = show_launcher(ui, &mut state, true);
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
        LoadedSettings {
            settings: Settings::default(),
            load_failed: false,
        },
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
        LoadedSettings {
            settings: Settings::default(),
            load_failed: false,
        },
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
        tab_notifier: crate::RepaintNotifier::new(),
        update_notifier: crate::RepaintNotifier::new(),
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

    // Cycle Ctrl+Tab across all 7 Settings tabs and wrap back to Ui without changing app.active.
    let ctrl = Modifiers::CTRL.plus(Modifiers::COMMAND);
    let expected_tabs = [
        crate::settings_view::SettingsTab::Editor,
        crate::settings_view::SettingsTab::FileFilters,
        crate::settings_view::SettingsTab::TextFilters,
        crate::settings_view::SettingsTab::SupportedFiletypes,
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
        .borrow_mut()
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
    let tx = app.update_manager.borrow_mut().start_dummy_update_for_test();
    tx.send(InAppUpdateEvent::OutputLine("Compiling contra".into()))
        .unwrap();
    app.request_close_tab(&ctx, 0);
    assert!(!app.allow_close);
    assert!(app.settings_dialog.open);
    assert_eq!(app.settings_dialog.active_tab(), SettingsTab::About);
    assert!(app.update_manager.borrow_mut().close_blocked_warning());

    // Finish the update and verify streaming output + post-install state.
    tx.send(InAppUpdateEvent::Finished(InAppUpdateResult::Succeeded))
        .unwrap();
    app.update_manager.borrow_mut().poll();
    assert!(!app.update_manager.borrow_mut().is_updating());
    assert!(!app.update_manager.borrow_mut().close_blocked_warning());
    assert_eq!(
        app.update_manager.borrow_mut().tab_bar_badge(),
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
        Self::with_app(ctx, app)
    }

    /// Opens the window that another one has requested, like the event loop does.
    fn open_requested(hub: &super::WindowHub) -> Self {
        let request = hub.take_request().expect("a window should be requested");
        let ctx = egui::Context::default();
        let app = (request.create)(&eframe::CreationContext::_new_kittest(ctx.clone()));
        Self::with_app(ctx, app)
    }

    fn with_app(ctx: egui::Context, app: ContraApp) -> Self {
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
    h.frame(vec![key_press_event(Key::Enter, Modifiers::NONE)]);
    assert_eq!(h.app.settings.tab_bar_position, TabBarPosition::Left);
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
    // The menu wraps from its last item back to the first, so this ends on the last.
    for _ in 0..2 {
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

#[test]
fn tab_ids_and_font_generations_are_unique_across_windows() {
    let mut windows = [(); 2].map(|()| {
        let ctx = egui::Context::default();
        ContraApp::new(&ctx, LaunchTarget::Empty, test_loaded_settings(), 1.0)
    });
    for app in &mut windows {
        app.push_launcher_tab();
    }
    let [a, b] = &windows;
    assert!(a.tabs.iter().all(|x| b.tabs.iter().all(|y| x.id != y.id)));
    assert_ne!(a.font_generation, b.font_generation);
}

/// Returns the hub of a window, prepared to open more windows.
fn hub_with_free_slots(h: &TabBarHarness) -> super::WindowHub {
    let hub = h.app.window.hub().clone();
    hub.set_free_slots(8);
    hub
}

fn click_tab_menu_item(h: &mut TabBarHarness, tab: u64, label: &str) {
    let out = h.right_click(h.tab_rect(tab).left_center() + egui::vec2(12.0, 0.0));
    let item = find_label_center(&out.shapes, label)
        .unwrap_or_else(|| panic!("menu item {label:?} should be shown"));
    h.click(item);
}

/// Opens a file diff, types into it, and adds a second tab next to it.
fn window_with_edited_diff(dir: &Path) -> TabBarHarness {
    let paths: Vec<PathBuf> = ["left.txt", "right.txt"].map(|n| dir.join(n)).into();
    for path in &paths {
        std::fs::write(path, "same\n").unwrap();
    }
    let target = LaunchTarget::Files {
        paths,
        labels: Vec::new(),
        output: None,
    };
    let mut h = TabBarHarness::with_first_tab(target, 2, TabBarPosition::Top);
    for _ in 0..200 {
        h.frame(vec![egui::Event::Text("edited ".into())]);
        if h.app.tabs[0].kind.has_unsaved() {
            return h;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    panic!("the diff should accept typing once it has loaded");
}

#[test]
fn moving_a_tab_to_a_new_window_keeps_its_edits_and_wakes_the_new_window() {
    let dir = tempfile::tempdir().unwrap();
    let mut first = window_with_edited_diff(dir.path());
    let hub = hub_with_free_slots(&first);
    let ids = first.ids();

    click_tab_menu_item(&mut first, ids[0], "Move to new window");
    assert_eq!(first.ids(), ids[1..]);
    assert!(!first.app.allow_close, "the other tab stays open");

    let mut second = TabBarHarness::open_requested(&hub);
    assert_eq!(second.ids(), ids[..1], "the tab keeps its id and is the only one");
    assert!(second.app.tabs[0].kind.has_unsaved());

    // Results of the tab's workers now have to wake the new window.
    let Tab::FileDiff(tab) = &second.app.tabs[0].kind else {
        panic!("expected the file diff");
    };
    let woken_window = tab.notifier.state.lock().unwrap().ctx.clone();
    assert!(woken_window == Some(second.ctx.clone()));

    // Closing the new window still asks about the edits, and undo still works.
    second.app.request_close_tab(&second.ctx.clone(), 0);
    assert_eq!(second.app.pending_close_id, Some(ids[0]));
    second.app.pending_close_id = None;
    second.app.focus_active_file_tab();
    for _ in 0..200 {
        if !second.app.tabs[0].kind.has_unsaved() {
            break;
        }
        second.frame(vec![key_press_event(Key::Z, Modifiers::COMMAND)]);
    }
    assert!(!second.app.tabs[0].kind.has_unsaved(), "undo history moves with the tab");

    // The only tab of a window has no reason to move to a new one.
    let out = second.right_click(second.tab_rect(ids[0]).left_center() + egui::vec2(12.0, 0.0));
    assert!(find_label_center(&out.shapes, "Close tab").is_some());
    assert!(find_label_center(&out.shapes, "Move to new window").is_none());
}

#[test]
fn dropping_a_tab_away_from_the_tab_bar_opens_a_new_window() {
    for position in [TabBarPosition::Top, TabBarPosition::Left] {
        let mut h = TabBarHarness::new(3, position);
        let hub = hub_with_free_slots(&h);
        let ids = h.ids();
        let far_away = egui::pos2(700.0, 500.0);

        let out = h.drag_and_hold(ids[1], far_away);
        assert!(find_label_center(&out.shapes, "Move to new window").is_some());
        h.frame(vec![key_press_event(Key::Escape, Modifiers::NONE)]);
        h.release(far_away);
        assert!(!hub.has_requests(), "Escape cancels the drag");
        assert_eq!(h.ids(), ids);

        // Overshooting the end of the tab bar a little still drops the tab there.
        h.frame(vec![]);
        let beyond_end = match position {
            TabBarPosition::Top => egui::pos2(1020.0, h.tab_rect(ids[0]).center().y),
            TabBarPosition::Left => egui::pos2(h.tab_rect(ids[0]).center().x, 620.0),
        };
        let out = h.drag_and_hold(ids[0], beyond_end);
        assert!(find_label_center(&out.shapes, "Move to new window").is_none());
        h.release(beyond_end);
        assert_eq!(h.ids(), [ids[1], ids[2], ids[0]], "{position:?}");

        h.frame(vec![]);
        h.drag_and_hold(ids[2], far_away);
        h.release(far_away);
        assert_eq!(h.ids(), [ids[1], ids[0]]);
        assert_eq!(TabBarHarness::open_requested(&hub).ids(), [ids[2]]);
    }
}

#[test]
fn a_dropped_tab_opens_its_window_at_the_pointer_where_positions_are_known() {
    let mut h = TabBarHarness::new(2, TabBarPosition::Top);
    let hub = hub_with_free_slots(&h);
    h.app.settings.window_size = [800.0, 600.0];
    let mut input = h.raw_input(vec![]);
    let viewport = input.viewports.entry(egui::ViewportId::ROOT).or_default();
    viewport.inner_rect =
        Some(egui::Rect::from_min_size(egui::pos2(100.0, 200.0), h.size));
    let app = &mut h.app;
    let _ = h.ctx.run(input, |ctx| {
        app.detach_tab(ctx, 1, Some(egui::pos2(500.0, 400.0)));
    });
    let viewport = hub.take_request().unwrap().viewport;
    let position = viewport.position.unwrap();
    // The pointer is at (600, 600) on the screen, which is inside the new window's top edge.
    let new_window = egui::Rect::from_min_size(position, egui::vec2(800.0, 40.0));
    assert!(new_window.contains(egui::pos2(600.0, 600.0)), "{position:?}");
    assert_eq!(viewport.inner_size, Some(egui::vec2(800.0, 600.0)));
}

#[test]
fn a_tab_can_move_to_another_open_window_and_the_emptied_window_closes() {
    let mut first = TabBarHarness::new(3, TabBarPosition::Top);
    let hub = hub_with_free_slots(&first);
    let ids = first.ids();
    click_tab_menu_item(&mut first, ids[2], "Move to new window");
    let mut second = TabBarHarness::open_requested(&hub);
    first.frame(vec![]);

    // Move the remaining tabs over one by one.
    let label = "Move to window \"New Comparison\"";
    click_tab_menu_item(&mut first, ids[0], label);
    assert_eq!(first.ids(), [ids[1]]);
    let out = second.frame(vec![]);
    assert_eq!(second.ids(), [ids[2], ids[0]]);
    assert_eq!(second.app.active, 1, "the tab that arrived is shown");
    assert!(root_viewport_cmds(&out).contains(&egui::ViewportCommand::Focus));

    second.frame(vec![]);
    click_tab_menu_item(&mut first, ids[1], &format!("{label} (2 tabs)"));
    assert!(first.app.tabs.is_empty());
    assert!(first.app.allow_close, "a window without tabs closes");
    first.frame(vec![]);
    second.frame(vec![]);
    assert_eq!(second.ids(), [ids[2], ids[0], ids[1]]);

    // A closing window is not offered as a target, and does not count as open.
    assert!(second.app.window.others().is_empty());
    let first_id = first.app.window.id();
    assert!(hub.contains(first_id));
    drop(first);
    assert!(!hub.contains(first_id), "the event loop sees that the window has closed");
}

#[test]
fn tabs_are_not_lost_when_their_new_window_fails_to_open_or_closes_early() {
    let oldest = TabBarHarness::new(1, TabBarPosition::Top);
    let hub = hub_with_free_slots(&oldest);
    let ctx = egui::Context::default();
    let app = ContraApp::new_in_window(
        hub.add_window(None),
        &ctx,
        LaunchTarget::Empty,
        test_loaded_settings(),
        1.0,
        StartupPrefetch::empty(),
    );
    let mut origin = TabBarHarness::with_app(ctx, app);
    origin.app.push_launcher_tab();
    origin.frame(vec![]);
    let ids = origin.ids();

    // The event loop drops the request if the window cannot be opened.
    click_tab_menu_item(&mut origin, ids[0], "Move to new window");
    assert_eq!(origin.ids(), ids[1..]);
    drop(hub.take_request().unwrap());
    origin.frame(vec![]);
    assert_eq!(origin.ids(), [ids[1], ids[0]], "the tab returns to its own window");

    // The target closes before it has taken the tab.
    let target = oldest.app.window.id();
    origin.app.send_tab(&origin.ctx.clone(), 0, target);
    assert_eq!(origin.ids(), [ids[0]]);
    drop(oldest);
    origin.frame(vec![]);
    assert_eq!(origin.ids(), [ids[0], ids[1]]);

    // Without a free slot, no window is requested and the tab stays.
    hub.set_free_slots(0);
    origin.app.detach_tab(&origin.ctx.clone(), 0, None);
    assert_eq!(origin.app.tabs.len(), 2);
}

#[test]
fn settings_changes_apply_to_all_windows() {
    let dir = tempfile::tempdir().unwrap();
    let mut first = window_with_edited_diff(dir.path());
    let hub = hub_with_free_slots(&first);
    let ids = first.ids();
    click_tab_menu_item(&mut first, ids[0], "Move to new window");
    let mut second = TabBarHarness::open_requested(&hub);
    let custom_theme = ThemeId::SolarizedLight;
    assert_ne!(first.app.settings.theme, custom_theme);
    first.app.settings.theme = custom_theme;
    first.app.settings.wrap_lines = true;
    first.app.settings.tab_bar_position = TabBarPosition::Left;
    first.app.settings.trim_blank_lines = true;
    first.app.settings.ui_zoom = 1.5;
    first.app.whitespace_for_open_tabs = Some(WhitespaceMode::All);
    first.app.settings.file_diff.ignore_whitespace = WhitespaceMode::All;
    first.app.prefs_dirty = true;
    first.frame(vec![]);
    second.frame(vec![]);

    let settings = &second.app.settings;
    assert_eq!(settings.theme, custom_theme);
    assert!(settings.wrap_lines);
    assert_eq!(settings.tab_bar_position, TabBarPosition::Left);
    second.frame(vec![]);
    assert_eq!(second.ctx.zoom_factor(), 1.5);
    let expected = Palette::for_theme(custom_theme);
    assert_eq!(second.ctx.style().visuals.dark_mode, expected.dark);
    assert!(second.app.applied_trim_blank_lines, "open tabs use the new filter options");
    let Tab::FileDiff(tab) = &second.app.tabs[0].kind else {
        panic!("expected the file diff");
    };
    assert_eq!(tab.whitespace_mode_for_test(), WhitespaceMode::All);

    // Both windows agree now, so nothing goes back and forth between them.
    let quiet = |h: &TabBarHarness| {
        h.app.shared_settings.theme == h.app.settings.theme && !h.app.prefs_dirty
    };
    assert!(quiet(&first) && quiet(&second));
    assert!(!first.app.receive_settings(&first.ctx.clone()));

    // A change to something else in the second window leaves the first change alone.
    second.app.settings.tab_width = 3;
    second.app.prefs_dirty = true;
    second.frame(vec![]);
    first.frame(vec![]);
    assert_eq!(first.app.settings.tab_width, 3);
    assert_eq!(first.app.settings.theme, custom_theme);

    // Each window has its own size.
    let size = second.app.settings.window_size;
    first.app.settings.window_size = [size[0] + 100.0, size[1]];
    first.app.settings.tab_width = 5;
    first.app.publish_settings();
    assert!(second.app.receive_settings(&second.ctx.clone()));
    assert_eq!(second.app.settings.tab_width, 5);
    assert_eq!(second.app.settings.window_size, size);
}

#[test]
fn an_update_wakes_a_remaining_window_after_the_window_that_started_it_has_closed() {
    use crate::self_update::{InAppUpdateEvent, InAppUpdateResult};

    let hub = super::WindowHub::default();
    let (first, second) = (hub.add_window(None), hub.add_window(None));
    first.attach(egui::Context::default());
    let ctx = egui::Context::default();
    let (woken_tx, woken) = std::sync::mpsc::channel();
    ctx.set_request_repaint_callback(move |_| {
        let _ = woken_tx.send(());
    });
    second.attach(ctx);

    let tx = second.updates().borrow_mut().start_dummy_update_for_test();
    tx.send(InAppUpdateEvent::Finished(InAppUpdateResult::Succeeded)).unwrap();
    assert!(woken.try_recv().is_err());
    drop(first);
    assert!(woken.try_recv().is_ok());
    assert!(second.updates().borrow_mut().poll());
}

#[test]
fn a_font_that_fails_in_one_window_is_not_undone_in_the_others() {
    let mut first = TabBarHarness::new(2, TabBarPosition::Top);
    let hub = hub_with_free_slots(&first);
    let ids = first.ids();
    click_tab_menu_item(&mut first, ids[0], "Move to new window");
    let mut second = TabBarHarness::open_requested(&hub);

    // Publish directly, as if the font had loaded in the first window.
    first.app.settings.ui_font_family = Some("No Such Font Family 123".into());
    first.app.publish_settings();
    second.frame(vec![]);
    assert_eq!(second.app.settings.ui_font_family, None, "the second window keeps its font");
    second.app.settings.wrap_lines = true;
    second.app.prefs_dirty = true;
    second.frame(vec![]);
    assert!(first.app.receive_settings(&first.ctx.clone()));
    assert!(first.app.settings.wrap_lines);
    assert!(first.app.settings.ui_font_family.is_some());
}

#[test]
fn a_running_update_only_keeps_the_last_window_open() {
    use crate::self_update::{InAppUpdateEvent, InAppUpdateResult};

    let mut first = TabBarHarness::new(2, TabBarPosition::Top);
    let hub = hub_with_free_slots(&first);
    let ids = first.ids();
    click_tab_menu_item(&mut first, ids[0], "Move to new window");
    let mut second = TabBarHarness::open_requested(&hub);

    let tx = first.app.update_manager.borrow_mut().start_dummy_update_for_test();
    second.frame(vec![]);
    assert!(second.app.update_manager.borrow().is_updating(), "windows share the updater");

    let first_ctx = first.ctx.clone();
    first.app.request_close_tab(&first_ctx, 0);
    assert!(first.app.allow_close, "the update can go on in the other window");
    // The first window is still there, but on its way out.
    let second_ctx = second.ctx.clone();
    second.app.request_close_tab(&second_ctx, 0);
    assert!(!second.app.allow_close, "the last window has to wait for the update");

    drop(first);
    tx.send(InAppUpdateEvent::Finished(InAppUpdateResult::Succeeded)).unwrap();
    second.frame(vec![]);
    second.app.request_close_tab(&second_ctx, 0);
    assert!(second.app.allow_close);
}
