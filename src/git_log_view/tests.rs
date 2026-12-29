use std::sync::Arc;

use eframe::egui::{Color32, FontId};

use crate::editor_pane::EditorViewOptions;
use crate::external_editor::ExternalEditorConfig;

use super::ansi::ansi_to_layout_job;
use super::modals::{
    ExternalSyncOutcome, MAX_MUTATION_LOG_BYTES, MAX_MUTATION_LOG_HIGH_WATER, TRUNCATED_LOG_BANNER,
};
use super::*;

#[test]
fn ansi_to_layout_job_parses_git_status_and_stat_colors() {
    let palette = Palette::dark();
    let font = FontId::monospace(12.0);
    let input = "\x1b[32mM\x1b[m\x1b[31mM\x1b[m src/main.rs\n\x1b[1;33mcommit abc\x1b[0m \x1b[38;2;10;20;30mrgb\x1b[m \x1b[32;48;2;31;32;33;48;5;0mbg-safe\x1b[m 日本語";
    let job = ansi_to_layout_job(input, &font, &palette);
    assert_eq!(job.text, "MM src/main.rs\ncommit abc rgb bg-safe 日本語");
    assert_eq!(job.sections[0].format.color, palette.status_added);
    assert_eq!(job.sections[1].format.color, palette.status_deleted);
    assert_eq!(job.sections[2].format.color, palette.editor_text);
    assert_eq!(job.sections[3].format.color, palette.status_error);
    assert_eq!(job.sections[5].format.color, Color32::from_rgb(10, 20, 30));
    assert_eq!(job.sections[7].format.color, palette.status_added);
}

fn sample_commit() -> GitLogCommit {
    GitLogCommit {
        full_hash: "0123456789abcdef0123456789abcdef01234567".into(),
        short_hash: "0123456".into(),
        date: "2026-12-18 18:00:00".into(),
        author_email: "dev@example.com".into(),
        branches: Vec::new(),
        subject: "Initial subject".into(),
        is_upstream_base: false,
        graph_display: None,
        occurrence: 0,
    }
}

fn noop_external_editor() -> ExternalEditorConfig {
    #[cfg(unix)]
    let command = "true {file}".into();
    #[cfg(not(unix))]
    let command = "cmd /c exit 0".into();
    ExternalEditorConfig {
        use_default_system_editor: false,
        command,
    }
}

#[test]
fn amend_modal_edits_internally_syncs_external_file_and_cleans_up_on_drop() {
    let mut state = AmendModalState::new(
        sample_commit(),
        "Initial subject\n\nBody text\n",
        ThemeId::Dark,
    );
    assert!(state.external_file.is_none());
    assert_eq!(
        state.editor.buf.rope().to_string(),
        "Initial subject\n\nBody text\n"
    );

    // Internal edit works without creating any temp file.
    assert!(state.editor.replace_content("Edited internally\n"));
    assert!(state.external_file.is_none());
    assert!(state.editor.buf.can_undo());

    // Launch failure cleans up the newly created temp file and records an error notice.
    let bad_ext = ExternalEditorConfig {
        use_default_system_editor: false,
        command: "/nonexistent/contra-missing-editor-bin {file}".into(),
    };
    state.open_in_external_editor(&bad_ext);
    assert!(state.external_file.is_none());
    assert!(state.notice.as_ref().is_some_and(|(_, is_err)| *is_err));

    // Opening in an external editor writes the current internal text to a 0o600 temp file.
    let ext_cfg = noop_external_editor();
    state.open_in_external_editor(&ext_cfg);
    let temp_path = state
        .external_file
        .as_ref()
        .expect("external temp file should be created")
        .path
        .clone();
    assert_eq!(
        std::fs::read_to_string(&temp_path).unwrap(),
        "Edited internally\n"
    );

    // External saves auto-reload back into EditorPane as an undoable edit.
    std::fs::write(&temp_path, "Edited in external editor\n\nExtra details\n").unwrap();
    assert_eq!(
        state.sync_from_external_file(true),
        ExternalSyncOutcome::Reloaded
    );
    assert_eq!(
        state.editor.buf.rope().to_string(),
        "Edited in external editor\n\nExtra details\n"
    );
    assert_eq!(
        state.sync_from_external_file(true),
        ExternalSyncOutcome::Unchanged
    );

    // Undo reverts the external reload back to the prior internal edit.
    assert!(state.editor.undo());
    assert_eq!(state.editor.buf.rope().to_string(), "Edited internally\n");

    // Re-opening after an internal edit updates the existing temp file in place.
    assert!(state.editor.replace_content("Second internal edit\n"));
    state.open_in_external_editor(&ext_cfg);
    assert_eq!(
        state.external_file.as_ref().unwrap().path,
        temp_path
    );
    assert_eq!(
        std::fs::read_to_string(&temp_path).unwrap(),
        "Second internal edit\n"
    );

    // Transient NotFound (e.g. external editor mid-atomic-rename) does not error or clear stamp.
    std::fs::remove_file(&temp_path).unwrap();
    assert_eq!(
        state.sync_from_external_file(true),
        ExternalSyncOutcome::Unchanged
    );

    // Re-opening after deletion recreates a fresh private (0o600) temp file.
    state.open_in_external_editor(&ext_cfg);
    let recreated_path = state.external_file.as_ref().unwrap().path.clone();
    assert_ne!(recreated_path, temp_path);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&recreated_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    // Invalid UTF-8 reports ReadError once and does not spam on subsequent polls,
    // while preserving the latched error message for Apply until valid UTF-8 is saved.
    std::fs::write(&recreated_path, [0xff_u8, 0xfe, 0xfd]).unwrap();
    assert_eq!(
        state.sync_from_external_file(true),
        ExternalSyncOutcome::ReadError
    );
    assert!(state.notice.as_ref().is_some_and(|(_, is_err)| *is_err));
    assert!(state.external_read_error().is_some());
    state.clear_error_notice();
    assert!(state.notice.is_none());
    assert_eq!(
        state.sync_from_external_file(true),
        ExternalSyncOutcome::Unchanged
    );
    assert!(state.external_read_error().is_some());
    std::fs::write(&recreated_path, "Recovered message\n").unwrap();
    assert_eq!(
        state.sync_from_external_file(true),
        ExternalSyncOutcome::Reloaded
    );
    assert!(state.external_read_error().is_none());

    // Dropping the modal state removes the temporary file.
    drop(state);
    assert!(!recreated_path.exists());
}

#[test]
fn amend_modal_autofocuses_types_handles_shortcuts_and_keeps_stable_height() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = egui::Context::default();
    crate::fonts::apply_ui_font_size(&ctx, 18.0);
    let palette = Palette::dark();
    let editor_cfg = AmendEditorConfig {
        font_size: 13.0,
        font_generation: 0,
        view_opts: EditorViewOptions::default(),
        wrap_to_window: true,
    };
    let ext_cfg = noop_external_editor();
    let mut tab = GitLogTab::new(&ctx, 1, dir.path().to_path_buf(), None);
    tab.load_handle = None;
    tab.amend_modal = Some(AmendModalState::new(sample_commit(), "", ThemeId::Dark));

    // Frame 0 requests focus on EditorPane (and triggers repaint); Frame 1 gains
    // focus (and triggers repaint); Frame 2 registers EditorPane's Tab focus lock;
    // Frame 3 delivers live typing, Enter, and Tab.
    for _ in 0..3 {
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
        });
    }
    let type_input = egui::RawInput {
        events: vec![
            egui::Event::Text("Hello".into()),
            egui::Event::Key {
                key: Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            },
            egui::Event::Key {
                key: Key::Tab,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            },
            egui::Event::Text("world".into()),
        ],
        ..Default::default()
    };
    let _ = ctx.run(type_input, |ctx| {
        tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
    });
    assert_eq!(
        tab.amend_modal
            .as_ref()
            .unwrap()
            .editor
            .buf
            .rope()
            .to_string(),
        "Hello\n        world"
    );

    // Window height stays stable across repeated repaints even with enlarged ui_font_size.
    let window_id = tab.id.with("amend_msg_modal");
    let mut heights = Vec::new();
    for _ in 0..4 {
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
        });
        let h = ctx.memory(|m| m.area_rect(window_id)).unwrap().height();
        heights.push(h);
    }
    assert!(
        (heights[3] - heights[1]).abs() < 1.0,
        "modal height should not grow across frames: {heights:?}"
    );

    // Ctrl+Enter on an effectively empty message keeps the modal open with an error notice.
    assert!(tab
        .amend_modal
        .as_mut()
        .unwrap()
        .editor
        .replace_content("# only comment\n"));
    let ctrl_enter = egui::RawInput {
        events: vec![egui::Event::Key {
            key: Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::COMMAND,
        }],
        ..Default::default()
    };
    let _ = ctx.run(ctrl_enter, |ctx| {
        tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
    });
    let modal = tab
        .amend_modal
        .as_mut()
        .expect("empty message should keep modal open");
    assert!(tab.mutation_modal.is_none());
    assert!(modal.notice.as_ref().is_some_and(|(_, is_err)| *is_err));

    // Ctrl+Z inside the modal undoes edits in the internal editor and clears the error notice.
    let ctrl_z = egui::RawInput {
        events: vec![egui::Event::Key {
            key: Key::Z,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::COMMAND,
        }],
        ..Default::default()
    };
    let _ = ctx.run(ctrl_z, |ctx| {
        tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
    });
    let modal = tab.amend_modal.as_ref().unwrap();
    assert_eq!(modal.editor.buf.rope().to_string(), "Hello\n        world");
    assert!(modal.notice.is_none());

    // Alt+E launches the configured external editor and strips any companion Text("e").
    let alt_e = egui::RawInput {
        events: vec![
            egui::Event::Key {
                key: Key::E,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::ALT,
            },
            egui::Event::Text("e".into()),
        ],
        ..Default::default()
    };
    let _ = ctx.run(alt_e, |ctx| {
        tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
    });
    let modal = tab.amend_modal.as_ref().unwrap();
    let ext_path = modal
        .external_file
        .as_ref()
        .expect("Alt+E should create external temp file")
        .path
        .clone();
    assert!(ext_path.exists());
    assert_eq!(modal.editor.buf.rope().to_string(), "Hello\n        world");

    // Escape while the editor context menu is open does not dismiss or prompt.
    tab.amend_modal.as_mut().unwrap().editor_context_menu_open = true;
    let esc = || egui::RawInput {
        events: vec![egui::Event::Key {
            key: Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        }],
        ..Default::default()
    };
    let _ = ctx.run(esc(), |ctx| {
        tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
    });
    assert!(tab.amend_modal.is_some());
    assert!(!tab.amend_modal.as_ref().unwrap().confirm_discard);

    // Escape with dirty edits opens the discard confirmation dialog instead of closing.
    tab.amend_modal.as_mut().unwrap().editor_context_menu_open = false;
    let _ = ctx.run(esc(), |ctx| {
        tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
    });
    assert!(tab.amend_modal.as_ref().unwrap().confirm_discard);

    // A second Escape dismisses the confirmation dialog and returns to editing.
    let _ = ctx.run(esc(), |ctx| {
        tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
    });
    let modal = tab.amend_modal.as_ref().unwrap();
    assert!(!modal.confirm_discard);
    assert_eq!(modal.editor.buf.rope().to_string(), "Hello\n        world");
    // Repaint one frame so the Amend modal buttons re-enable after the dialog closes.
    let cancel_frame = ctx.run(egui::RawInput::default(), |ctx| {
        tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
    });

    let find_button_center = |shapes: &[egui::epaint::ClippedShape], label: &str| {
        fn visit(shape: &egui::epaint::Shape, label: &str) -> Option<egui::Pos2> {
            match shape {
                egui::epaint::Shape::Text(t) if t.galley.text() == label => {
                    Some(t.pos + t.galley.rect.center().to_vec2())
                }
                egui::epaint::Shape::Vec(v) => v.iter().find_map(|s| visit(s, label)),
                _ => None,
            }
        }
        shapes.iter().find_map(|c| visit(&c.shape, label))
    };
    let click_button = |pos: egui::Pos2, pressed: bool| egui::RawInput {
        events: vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: Modifiers::NONE,
            },
        ],
        ..Default::default()
    };

    // Clicking the Cancel button on a dirty modal also opens the discard confirmation dialog.
    assert!(find_button_center(&cancel_frame.shapes, "Apply (Ctrl+Enter)").is_some());
    assert!(find_button_center(&cancel_frame.shapes, "Editor (Alt+E)").is_some());
    let cancel_pos = find_button_center(&cancel_frame.shapes, "Cancel (ESC)")
        .expect("Cancel (ESC) button should be painted");
    let _ = ctx.run(click_button(cancel_pos, true), |ctx| {
        tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
    });
    let confirm_out = ctx.run(click_button(cancel_pos, false), |ctx| {
        tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
    });
    assert!(tab.amend_modal.as_ref().unwrap().confirm_discard);

    // Clicking "Discard" closes the modal and removes the external temp file.
    let discard_pos = find_button_center(&confirm_out.shapes, "Discard")
        .expect("Discard button should be painted");
    let _ = ctx.run(click_button(discard_pos, true), |ctx| {
        tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
    });
    let _ = ctx.run(click_button(discard_pos, false), |ctx| {
        tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
    });
    assert!(tab.amend_modal.is_none());
    assert!(!ext_path.exists());

    // Escape on a clean modal whose external file was edited before the poll tick
    // syncs the external save first and prompts before discarding.
    tab.amend_modal = Some(AmendModalState::new(sample_commit(), "Clean\n", ThemeId::Dark));
    tab.amend_modal
        .as_mut()
        .unwrap()
        .open_in_external_editor(&ext_cfg);
    let ext_path2 = tab
        .amend_modal
        .as_ref()
        .unwrap()
        .external_file
        .as_ref()
        .unwrap()
        .path
        .clone();
    std::fs::write(&ext_path2, "Edited externally\n").unwrap();
    let _ = ctx.run(esc(), |ctx| {
        tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
    });
    assert!(tab.amend_modal.as_ref().unwrap().confirm_discard);
    assert_eq!(
        tab.amend_modal
            .as_ref()
            .unwrap()
            .editor
            .buf
            .rope()
            .to_string(),
        "Edited externally\n"
    );
    tab.amend_modal = None;
    assert!(!ext_path2.exists());

    // Escape on a clean modal closes immediately without prompting.
    tab.amend_modal = Some(AmendModalState::new(sample_commit(), "Clean\n", ThemeId::Dark));
    let _ = ctx.run(egui::RawInput::default(), |ctx| {
        tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
    });
    let _ = ctx.run(esc(), |ctx| {
        tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
    });
    assert!(tab.amend_modal.is_none());
}

#[test]
fn initial_focus_stays_on_first_row_when_meta_arrives_after_commits() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = egui::Context::default();
    let (tx, rx) = std::sync::mpsc::channel();
    let handle = GitLogStreamHandle::from_receiver(rx);
    let mut tab = GitLogTab::new_with_stream(2, dir.path().to_path_buf(), None, handle);

    // Commits arrive before Meta; initial selection is provisionally row 0 (first commit).
    tx.send(GitLogEvent::CommitsBatch(vec![sample_commit()])).unwrap();
    tab.poll_background(&ctx);
    assert_eq!(tab.selected_row, Some(0));
    assert!(matches!(tab.rows[0], GitLogRow::Commit(_)));

    // Meta arrives with main_dirty == true -> [Local changes] becomes row 0, and
    // because the user hasn't interacted yet, focus moves to row 0 ([Local changes]).
    tx.send(GitLogEvent::Meta {
        android_repo: None,
        main_dirty: true,
        parent_repo: None,
        submodules: Vec::new(),
    })
    .unwrap();
    tab.poll_background(&ctx);
    assert_eq!(tab.selected_row, Some(0));
    assert!(matches!(tab.rows[0], GitLogRow::LocalChanges));

    // Once the user explicitly selects the commit row (row 1), a subsequent Meta
    // update inserting another header keeps the user's commit selected (shifted to row 2).
    tab.set_selected_row(Some(1));
    tab.user_selected = true;
    tx.send(GitLogEvent::Meta {
        android_repo: None,
        main_dirty: true,
        parent_repo: Some(dir.path().to_path_buf()),
        submodules: Vec::new(),
    })
    .unwrap();
    tab.poll_background(&ctx);
    assert_eq!(tab.selected_row, Some(2));
    assert!(matches!(tab.rows[2], GitLogRow::Commit(_)));

    // Post-refresh restore: when CommitsBatch restores pending_restore_key before
    // Meta arrives, Meta keeps that restored commit selected instead of snapping to row 0.
    let mut commit2 = sample_commit();
    commit2.full_hash = "2222222222222222222222222222222222222222".into();
    commit2.short_hash = "2222222".into();
    let (tx2, rx2) = std::sync::mpsc::channel();
    let mut tab2 = GitLogTab::new_with_stream(
        3,
        dir.path().to_path_buf(),
        None,
        GitLogStreamHandle::from_receiver(rx2),
    );
    tab2.pending_restore_key = Some(GitLogRow::Commit(Box::new(commit2.clone())).stable_key());
    tx2.send(GitLogEvent::CommitsBatch(vec![sample_commit(), commit2.clone()]))
        .unwrap();
    tab2.poll_background(&ctx);
    assert_eq!(tab2.selected_row, Some(1));
    assert!(tab2.user_selected);
    tx2.send(GitLogEvent::Meta {
        android_repo: None,
        main_dirty: true,
        parent_repo: None,
        submodules: Vec::new(),
    })
    .unwrap();
    tab2.poll_background(&ctx);
    assert_eq!(tab2.selected_row, Some(2));
    assert_eq!(
        tab2.selected_key.as_deref(),
        Some(GitLogRow::Commit(Box::new(commit2)).stable_key().as_str())
    );

    // Post-amend/inject refresh where the old commit hash vanished: even when
    // CommitsBatch arrives before Meta, fallback lands on row 0 ([Local changes]).
    let (tx3, rx3) = std::sync::mpsc::channel();
    let mut tab3 = GitLogTab::new_with_stream(
        4,
        dir.path().to_path_buf(),
        None,
        GitLogStreamHandle::from_receiver(rx3),
    );
    tab3.pending_restore_key = Some("commit:deadbeef".into());
    tx3.send(GitLogEvent::CommitsBatch(vec![sample_commit()]))
        .unwrap();
    tab3.poll_background(&ctx);
    assert_eq!(tab3.selected_row, Some(0));
    tx3.send(GitLogEvent::Meta {
        android_repo: None,
        main_dirty: true,
        parent_repo: None,
        submodules: Vec::new(),
    })
    .unwrap();
    tab3.poll_background(&ctx);
    assert_eq!(tab3.selected_row, Some(0));
    assert!(matches!(tab3.rows[0], GitLogRow::LocalChanges));

    // Pressing Space (toggle_base_on_selected) on row 0 before Meta arrives marks
    // user_selected so Meta keeps focus on that commit instead of snapping to row 0.
    let (tx4, rx4) = std::sync::mpsc::channel();
    let mut tab4 = GitLogTab::new_with_stream(
        5,
        dir.path().to_path_buf(),
        None,
        GitLogStreamHandle::from_receiver(rx4),
    );
    tx4.send(GitLogEvent::CommitsBatch(vec![sample_commit()]))
        .unwrap();
    tab4.poll_background(&ctx);
    tab4.toggle_base_on_selected();
    assert!(tab4.user_selected);
    tx4.send(GitLogEvent::Meta {
        android_repo: None,
        main_dirty: true,
        parent_repo: None,
        submodules: Vec::new(),
    })
    .unwrap();
    tab4.poll_background(&ctx);
    assert_eq!(tab4.selected_row, Some(1));
    assert!(matches!(tab4.rows[1], GitLogRow::Commit(_)));
}

#[test]
fn mutation_modal_streams_output_auto_closes_on_success_and_stays_open_on_failure() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = egui::Context::default();
    let palette = Palette::dark();
    let editor_cfg = AmendEditorConfig {
        font_size: 13.0,
        font_generation: 0,
        view_opts: EditorViewOptions::default(),
        wrap_to_window: true,
    };
    let ext_cfg = noop_external_editor();
    let mut tab = GitLogTab::new(&ctx, 10, dir.path().to_path_buf(), None);
    tab.load_handle = None;

    let make_test_handle = || {
        let (tx, rx) = std::sync::mpsc::channel();
        let cancel = std::sync::Arc::new(crate::git_vcs::LfsCancelToken::new());
        let handle = GitLogMutationHandle::from_parts(rx, std::sync::Arc::clone(&cancel));
        (tx, cancel, handle)
    };

    // 1. Success path: dialog stays open while running, ignores Esc, streams output,
    // and closes automatically once all commands succeed.
    let (tx, _cancel, handle) = make_test_handle();
    tab.start_mutation(
        "Inject into 1234567".into(),
        "Injecting 1 file(s) into 1234567...".into(),
        handle,
    );
    assert!(tab.is_mutating());
    assert!(tab.has_modal_open());

    tx.send(GitLogMutationEvent::Output("$ git add -- a.txt\n".into()))
        .unwrap();
    tx.send(GitLogMutationEvent::Output("stdout line\n".into()))
        .unwrap();
    let esc = egui::RawInput {
        events: vec![egui::Event::Key {
            key: Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        }],
        ..Default::default()
    };
    let _ = ctx.run(esc.clone(), |ctx| {
        tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
    });
    assert!(
        tab.mutation_modal.is_some(),
        "Esc must not close the execution dialog while commands are still running"
    );
    assert_eq!(
        tab.mutation_modal.as_ref().unwrap().log,
        "$ git add -- a.txt\nstdout line\n"
    );

    tx.send(GitLogMutationEvent::Finished(
        GitLogMutationOutcome::Succeeded {
            summary: "Injected 1 file(s) into 1234567.".into(),
            has_warnings: false,
        },
    ))
    .unwrap();
    let _ = ctx.run(egui::RawInput::default(), |ctx| {
        tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
    });
    assert!(
        tab.mutation_modal.is_none(),
        "dialog should close automatically when all commands succeed"
    );
    assert_eq!(
        tab.status_message.as_deref(),
        Some("Injected 1 file(s) into 1234567.")
    );

    // 2. Failure path: dialog stays open with full streamed log and closes on Esc.
    let (tx_err, _cancel_err, handle_err) = make_test_handle();
    tab.start_mutation(
        "Amend Commit Message (1234567)".into(),
        "Amending 1234567...".into(),
        handle_err,
    );
    for i in 0..40 {
        tx_err
            .send(GitLogMutationEvent::Output(format!("log line {i}\n")))
            .unwrap();
    }
    tx_err
        .send(GitLogMutationEvent::Finished(
            GitLogMutationOutcome::Failed("git commit --amend failed (exit code 1).".into()),
        ))
        .unwrap();

    let _ = ctx.run(egui::RawInput::default(), |ctx| {
        tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
    });
    assert!(!tab.is_mutating());
    let modal = tab
        .mutation_modal
        .as_ref()
        .expect("dialog should stay open when a git command fails");
    assert!(modal.log.contains("log line 0\n"));
    assert!(modal.log.contains("log line 39\n"));
    assert!(matches!(modal.status, MutationStatus::Failed(_)));

    // Pressing Esc after failure closes the dialog.
    let _ = ctx.run(esc, |ctx| {
        tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
    });
    assert!(
        tab.mutation_modal.is_none(),
        "dialog should close on Esc once finished with failure"
    );
}

#[test]
fn mutation_modal_buttons_disconnect_scroll_and_tail_truncation() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = egui::Context::default();
    let palette = Palette::dark();
    let editor_cfg = AmendEditorConfig {
        font_size: 13.0,
        font_generation: 0,
        view_opts: EditorViewOptions::default(),
        wrap_to_window: true,
    };
    let ext_cfg = noop_external_editor();
    let mut tab = GitLogTab::new(&ctx, 11, dir.path().to_path_buf(), None);
    tab.load_handle = None;

    let find_button_center = |shapes: &[egui::epaint::ClippedShape], label: &str| {
        fn visit(shape: &egui::epaint::Shape, label: &str) -> Option<egui::Pos2> {
            match shape {
                egui::epaint::Shape::Text(t) if t.galley.text() == label => {
                    Some(t.pos + t.galley.rect.center().to_vec2())
                }
                egui::epaint::Shape::Vec(v) => v.iter().find_map(|s| visit(s, label)),
                _ => None,
            }
        }
        shapes.iter().find_map(|c| visit(&c.shape, label))
    };
    let click_button = |pos: egui::Pos2, pressed: bool| egui::RawInput {
        events: vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: Modifiers::NONE,
            },
        ],
        ..Default::default()
    };

    // 1. Close button is disabled while running; worker disconnect marks it Failed.
    let (tx, rx) = std::sync::mpsc::channel();
    let cancel = std::sync::Arc::new(crate::git_vcs::LfsCancelToken::new());
    tab.start_mutation(
        "Inject into abcdef1".into(),
        "Injecting 1 file(s) into abcdef1...".into(),
        GitLogMutationHandle::from_parts(rx, cancel),
    );
    for i in 0..500 {
        tx.send(GitLogMutationEvent::Output(format!("stream line {i}\n")))
            .unwrap();
    }
    // Frame 0 is egui's window sizing pass; frame 1 paints the modal and settles scroll.
    let _ = ctx.run(egui::RawInput::default(), |ctx| {
        tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
    });
    let running_out = ctx.run(egui::RawInput::default(), |ctx| {
        tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
    });
    let close_pos = find_button_center(&running_out.shapes, "Close")
        .expect("Close button should be rendered while running");
    let _ = ctx.run(click_button(close_pos, true), |ctx| {
        tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
    });
    let _ = ctx.run(click_button(close_pos, false), |ctx| {
        tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
    });
    assert!(
        tab.mutation_modal.is_some(),
        "disabled Close button must not dismiss dialog while running"
    );

    // Verify ScrollArea scrolled all the way to the bottom of the 500 streamed lines
    // (catches outer/inner `item_spacing.y` stride mismatch on multi-hundred-line logs).
    let font_id = egui::TextStyle::Monospace.resolve(&ctx.style());
    // Verify the final line is actually painted on-screen (not scrolled past
    // `inner_rect.min.y` into the clip margin on the `scroll_to_bottom` pass).
    assert!(
        find_button_center(&running_out.shapes, "stream line 499").is_some(),
        "expected tail line 'stream line 499' to be painted inside the mutation log"
    );
    let expected_row_h = ctx.fonts_mut(|f| f.row_height(&font_id));
    let scroll_y = tab.mutation_modal.as_ref().unwrap().scroll_y;
    assert!(
        scroll_y > 500.0 * expected_row_h - 450.0,
        "expected scroll offset near bottom of 500 lines (row_h={expected_row_h}), got {scroll_y}"
    );
    // Streaming another chunk must not override `stick_to_bottom` with a forced snap.
    assert!(!tab.mutation_modal.as_ref().unwrap().scroll_to_bottom);
    tx.send(GitLogMutationEvent::Output("stream line 500\n".into()))
        .unwrap();
    let _ = ctx.run(egui::RawInput::default(), |ctx| {
        tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
    });
    assert!(!tab.mutation_modal.as_ref().unwrap().scroll_to_bottom);
    // Dropping sender simulates unexpected worker termination -> transitions to Failed.
    drop(tx);
    let failed_out = ctx.run(egui::RawInput::default(), |ctx| {
        tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
    });
    assert!(!tab.is_mutating());
    let modal = tab.mutation_modal.as_ref().unwrap();
    assert!(matches!(modal.status, MutationStatus::Failed(_)));
    assert!(modal
        .log
        .contains("Git operation worker terminated unexpectedly."));

    // Verify Copy button copies the full streamed log.
    let copy_pos = find_button_center(&failed_out.shapes, "Copy")
        .expect("Copy button should be rendered");
    let _ = ctx.run(click_button(copy_pos, true), |ctx| {
        tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
    });
    let copy_out = ctx.run(click_button(copy_pos, false), |ctx| {
        tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
    });
    assert!(
        copy_out.platform_output.commands.iter().any(|cmd| matches!(
            cmd,
            egui::OutputCommand::CopyText(text)
                if text.contains("stream line 0\n") && text.contains("stream line 79\n")
        )),
        "Copy button should copy the full log to clipboard"
    );

    // Verify clicking Close after failure dismisses the dialog.
    let close_pos = find_button_center(&copy_out.shapes, "Close")
        .expect("Close button should be rendered after failure");
    let _ = ctx.run(click_button(close_pos, true), |ctx| {
        tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
    });
    let _ = ctx.run(click_button(close_pos, false), |ctx| {
        tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
    });
    assert!(
        tab.mutation_modal.is_none(),
        "clicking Close after failure should close the dialog"
    );

    // 2. Tail-preserving truncation uses hysteresis (trimming only past the high-water
    // mark), coalesces batched appends, keeps newest lines, and handles UTF-8 safely.
    let (_tx2, rx2) = std::sync::mpsc::channel();
    let handle2 = GitLogMutationHandle::from_parts(
        rx2,
        std::sync::Arc::new(crate::git_vcs::LfsCancelToken::new()),
    );
    let mut state = MutationModalState::new(99, "t".into(), "a".into(), handle2);
    let repeated = "日本語line\n".repeat(45_000);
    state.append_output(&repeated);
    assert!(
        state.log.len() > MAX_MUTATION_LOG_BYTES
            && state.log.len() <= MAX_MUTATION_LOG_HIGH_WATER,
        "buffer between target and high-water mark should not trim yet"
    );
    assert!(!state.log.starts_with(TRUNCATED_LOG_BANNER));
    state.append_batch(&[repeated.as_str(), "FINAL_ERROR_LINE\n"]);
    assert!(state.log.len() <= MAX_MUTATION_LOG_BYTES);
    assert!(state.log.starts_with(TRUNCATED_LOG_BANNER));
    assert!(state.log.ends_with("FINAL_ERROR_LINE\n"));
    assert_eq!(state.log.matches(TRUNCATED_LOG_BANNER).count(), 1);
    let cap_after_trim = state.log.capacity();
    state.append_output("TAIL\n");
    assert_eq!(state.log.capacity(), cap_after_trim);
    assert!(state.log.ends_with("TAIL\n"));
}

#[test]
fn mutation_modal_cancel_button_and_exit_zero_warnings_behavior() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = egui::Context::default();
    let palette = Palette::dark();
    let editor_cfg = AmendEditorConfig {
        font_size: 13.0,
        font_generation: 0,
        view_opts: EditorViewOptions::default(),
        wrap_to_window: true,
    };
    let ext_cfg = noop_external_editor();
    let mut tab = GitLogTab::new(&ctx, 12, dir.path().to_path_buf(), None);
    tab.load_handle = None;

    let find_button_center = |shapes: &[egui::epaint::ClippedShape], label: &str| {
        fn visit(shape: &egui::epaint::Shape, label: &str) -> Option<egui::Pos2> {
            match shape {
                egui::epaint::Shape::Text(t) if t.galley.text() == label => {
                    Some(t.pos + t.galley.rect.center().to_vec2())
                }
                egui::epaint::Shape::Vec(v) => v.iter().find_map(|s| visit(s, label)),
                _ => None,
            }
        }
        shapes.iter().find_map(|c| visit(&c.shape, label))
    };
    let click_button = |pos: egui::Pos2, pressed: bool| egui::RawInput {
        events: vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: Modifiers::NONE,
            },
        ],
        ..Default::default()
    };

    // 1. Clicking Cancel while running signals cancellation and transitions to Cancelling,
    // then Cancelled unlocks Close/Esc.
    let (tx, rx) = std::sync::mpsc::channel();
    let cancel = std::sync::Arc::new(crate::git_vcs::LfsCancelToken::new());
    tab.start_mutation(
        "Amend Commit Message (abcdef1)".into(),
        "Amending abcdef1...".into(),
        GitLogMutationHandle::from_parts(rx, std::sync::Arc::clone(&cancel)),
    );
    let _ = ctx.run(egui::RawInput::default(), |ctx| {
        tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
    });
    let running_out = ctx.run(egui::RawInput::default(), |ctx| {
        tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
    });
    let cancel_pos = find_button_center(&running_out.shapes, "Cancel")
        .expect("Cancel button should be visible while running");
    let _ = ctx.run(click_button(cancel_pos, true), |ctx| {
        tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
    });
    let _ = ctx.run(click_button(cancel_pos, false), |ctx| {
        tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
    });
    assert!(cancel.is_cancelled(), "Cancel button must cancel the token");
    assert!(matches!(
        tab.mutation_modal.as_ref().unwrap().status,
        MutationStatus::Cancelling
    ));

    tx.send(GitLogMutationEvent::Finished(
        GitLogMutationOutcome::Cancelled("Amend cancelled during git rebase.".into()),
    ))
    .unwrap();
    let _ = ctx.run(egui::RawInput::default(), |ctx| {
        tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
    });
    assert!(!tab.is_mutating());
    assert!(matches!(
        tab.mutation_modal.as_ref().unwrap().status,
        MutationStatus::Cancelled(_)
    ));
    let esc = egui::RawInput {
        events: vec![egui::Event::Key {
            key: Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        }],
        ..Default::default()
    };
    let _ = ctx.run(esc.clone(), |ctx| {
        tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
    });
    assert!(tab.mutation_modal.is_none());

    // 2. Exit-0 completion with warnings keeps the dialog open so the user sees them.
    let (tx_warn, rx_warn) = std::sync::mpsc::channel();
    let cancel_warn = std::sync::Arc::new(crate::git_vcs::LfsCancelToken::new());
    tab.start_mutation(
        "Inject into abcdef1".into(),
        "Injecting 1 file(s) into abcdef1...".into(),
        GitLogMutationHandle::from_parts(rx_warn, cancel_warn),
    );
    tx_warn
        .send(GitLogMutationEvent::Output(
            "Applying autostash resulted in conflicts.\n".into(),
        ))
        .unwrap();
    tx_warn
        .send(GitLogMutationEvent::Finished(
            GitLogMutationOutcome::Succeeded {
                summary: "Injected 1 file(s) into abcdef1.".into(),
                has_warnings: true,
            },
        ))
        .unwrap();
    let _ = ctx.run(egui::RawInput::default(), |ctx| {
        tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
    });
    let modal = tab
        .mutation_modal
        .as_ref()
        .expect("exit-0 warning must keep mutation dialog open");
    assert!(matches!(
        modal.status,
        MutationStatus::SucceededWithWarnings(_)
    ));
    assert_eq!(
        tab.status_message.as_deref(),
        Some("Injected 1 file(s) into abcdef1.")
    );
    let _ = ctx.run(esc, |ctx| {
        tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
    });
    assert!(tab.mutation_modal.is_none());
}

#[test]
fn failed_amend_restores_user_draft_when_mutation_dialog_closes() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = egui::Context::default();
    let palette = Palette::dark();
    let editor_cfg = AmendEditorConfig {
        font_size: 13.0,
        font_generation: 0,
        view_opts: EditorViewOptions::default(),
        wrap_to_window: true,
    };
    let ext_cfg = noop_external_editor();
    let mut tab = GitLogTab::new(&ctx, 77, dir.path().to_path_buf(), None);
    tab.load_handle = None;

    tab.open_test_amend_modal(false);
    tab.amend_modal
        .as_mut()
        .unwrap()
        .editor
        .replace_content("Carefully written multi-paragraph draft\n\nBody text\n");

    // Trigger Apply via Ctrl+Enter against an uninitialized repo so `git commit --amend` fails.
    let ctrl_enter = egui::RawInput {
        events: vec![egui::Event::Key {
            key: Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::COMMAND,
        }],
        ..Default::default()
    };
    let _ = ctx.run(ctrl_enter, |ctx| {
        tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
    });
    assert!(tab.amend_modal.is_none());
    assert!(tab.mutation_modal.is_some());
    assert!(
        tab.has_unsaved_changes(),
        "stashed amend draft must still count as unsaved while mutation runs or awaits dismissal"
    );

    // Wait for the background amend worker to report failure.
    let deadline = Instant::now() + Duration::from_secs(15);
    while tab.is_mutating() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            tab.poll_mutation(ctx);
        });
    }
    assert!(!tab.is_mutating());
    assert!(matches!(
        tab.mutation_modal.as_ref().unwrap().status,
        MutationStatus::Failed(_)
    ));

    // Dismissing the failure log with Escape restores `AmendModalState` with the user's draft intact.
    let esc = egui::RawInput {
        events: vec![egui::Event::Key {
            key: Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        }],
        ..Default::default()
    };
    let _ = ctx.run(esc, |ctx| {
        tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
    });
    assert!(tab.mutation_modal.is_none());
    let restored = tab
        .amend_modal
        .as_ref()
        .expect("closing failed mutation dialog must restore AmendModalState");
    assert_eq!(
        restored.editor.buf.rope().to_string(),
        "Carefully written multi-paragraph draft\n\nBody text\n"
    );
    assert!(restored.notice.as_ref().is_some_and(|(_, is_err)| *is_err));
}

#[test]
fn preview_selection_debounce_and_font_generation_cache_invalidation() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = egui::Context::default();
    let palette = Palette::for_theme(ThemeId::Dark);
    let mut tab = GitLogTab::new(&ctx, 88, dir.path().to_path_buf(), None);
    tab.load_handle = None;
    tab.rows = vec![
        GitLogRow::LocalChanges,
        GitLogRow::AllSubmodules,
    ];
    tab.set_selected_row(Some(0));

    // Initial selection spawns immediately without debounce.
    tab.ensure_preview_for_selection(&ctx);
    assert_eq!(tab.preview_generation, 1);
    assert!(tab.preview_debounce.is_none());

    // Rapid selection change arms the debounce timer instead of spawning immediately.
    tab.set_selected_row(Some(1));
    tab.ensure_preview_for_selection(&ctx);
    assert_eq!(tab.preview_generation, 1);
    assert!(tab.preview_debounce.is_some());

    // Once the debounce deadline passes, the preview worker spawns.
    std::thread::sleep(PREVIEW_DEBOUNCE + Duration::from_millis(10));
    tab.ensure_preview_for_selection(&ctx);
    assert_eq!(tab.preview_generation, 2);
    assert!(tab.preview_debounce.is_none());

    // `cached_preview_galley` hits on matching keys and rebuilds when `font_generation` advances.
    let mut cache: PreviewGalleyCache = None;
    let font_id = FontId::monospace(12.0);
    let _ = ctx.run(egui::RawInput::default(), |ctx| {
        egui::CentralPanel::default().show(ctx, |ui| {
            let g1 = cached_preview_galley(ui, &mut cache, 1, 0, "hello", &font_id, &palette);
            let g2 = cached_preview_galley(ui, &mut cache, 1, 0, "ignored", &font_id, &palette);
            assert!(Arc::ptr_eq(&g1, &g2), "same key must hit galley cache");
            assert_eq!(g2.text(), "hello");
            let g3 = cached_preview_galley(ui, &mut cache, 1, 1, "world", &font_id, &palette);
            assert!(
                !Arc::ptr_eq(&g1, &g3) && g3.text() == "world",
                "font_generation bump must invalidate cached preview galley"
            );
            let gamma_palette = palette.clone().with_text_color_gamma(0.6);
            let g4 = cached_preview_galley(
                ui,
                &mut cache,
                1,
                1,
                "\x1b[35mmagenta\x1b[0m \x1b[38;2;128;128;128mgray\x1b[0m",
                &font_id,
                &gamma_palette,
            );
            assert!(
                !Arc::ptr_eq(&g3, &g4),
                "text_color_gamma change must invalidate cached preview galley"
            );
            let raw_job = ansi::ansi_to_layout_job(
                "\x1b[35mmagenta\x1b[0m \x1b[38;2;128;128;128mgray\x1b[0m",
                &font_id,
                &palette,
            );
            let gamma_job = ansi::ansi_to_layout_job(
                "\x1b[35mmagenta\x1b[0m \x1b[38;2;128;128;128mgray\x1b[0m",
                &font_id,
                &gamma_palette,
            );
            assert!(
                gamma_job.sections[0].format.color.r() < raw_job.sections[0].format.color.r(),
                "ANSI magenta must darken under text_color_gamma < 1.0"
            );
            let raw_gray = raw_job.sections.last().unwrap().format.color;
            let gamma_gray = gamma_job.sections.last().unwrap().format.color;
            assert!(
                gamma_gray.r() < raw_gray.r(),
                "ANSI truecolor must darken under text_color_gamma < 1.0"
            );
        });
    });
}

#[test]
fn edit_buttons_and_context_menu_disable_for_pushed_and_merge_blocked_commits() {
    let bare_dir = tempfile::tempdir().unwrap();
    let work_dir = tempfile::tempdir().unwrap();
    let run_git = |dir: &Path, args: &[&str]| -> String {
        let out = std::process::Command::new("git")
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "Tester")
            .env("GIT_AUTHOR_EMAIL", "tester@example.com")
            .env("GIT_COMMITTER_NAME", "Tester")
            .env("GIT_COMMITTER_EMAIL", "tester@example.com")
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };

    run_git(bare_dir.path(), &["init", "-q", "--bare"]);
    run_git(work_dir.path(), &["init", "-q", "-b", "main"]);
    run_git(
        work_dir.path(),
        &["remote", "add", "origin", bare_dir.path().to_str().unwrap()],
    );
    std::fs::write(work_dir.path().join("file.txt"), "pushed\n").unwrap();
    run_git(work_dir.path(), &["add", "file.txt"]);
    run_git(work_dir.path(), &["commit", "-q", "-m", "pushed commit"]);
    let pushed_hash = run_git(work_dir.path(), &["rev-parse", "HEAD"]);
    run_git(work_dir.path(), &["push", "-q", "-u", "origin", "main"]);

    std::fs::write(work_dir.path().join("file.txt"), "local\n").unwrap();
    run_git(work_dir.path(), &["add", "file.txt"]);
    run_git(work_dir.path(), &["commit", "-q", "-m", "local commit"]);
    let local_hash = run_git(work_dir.path(), &["rev-parse", "HEAD"]);

    let make_commit = |hash: &str, subject: &str| GitLogCommit {
        full_hash: hash.to_owned(),
        short_hash: hash[..7].to_owned(),
        date: "2026-12-20 09:00:00".into(),
        author_email: "tester@example.com".into(),
        branches: Vec::new(),
        is_upstream_base: false,
        subject: subject.to_owned(),
        graph_display: None,
        occurrence: 0,
    };
    let local_commit = make_commit(&local_hash, "local commit");
    let pushed_commit = make_commit(&pushed_hash, "pushed commit");

    let ctx = egui::Context::default();
    crate::fonts::FontState::default().install(&ctx);
    let palette = Palette::dark();
    let (tx, rx) = std::sync::mpsc::channel();
    let mut tab = GitLogTab::new_with_stream(
        99,
        work_dir.path().to_path_buf(),
        None,
        GitLogStreamHandle::from_receiver(rx),
    );
    tx.send(GitLogEvent::CommitsBatch(vec![
        local_commit.clone(),
        pushed_commit.clone(),
    ]))
    .unwrap();
    tab.poll_background(&ctx);

    // While editability is still loading, both buttons stay disabled.
    let loading_state = tab.commit_edit_action_state(Some(&local_commit));
    assert!(!loading_state.can_inject);
    assert!(!loading_state.can_amend);

    // Once editability arrives, local commit is enabled and pushed commit is disabled.
    tx.send(GitLogEvent::Editability(CommitEditability::Partitioned {
        editable: HashSet::from([local_hash.clone()]),
        other_reason: CommitEditBlockReason::OnRemote,
    }))
    .unwrap();
    tx.send(GitLogEvent::Done { elapsed_ms: 1.0 }).unwrap();
    tab.poll_background(&ctx);

    let local_state = tab.commit_edit_action_state(Some(&local_commit));
    assert!(local_state.can_inject);
    assert!(local_state.can_amend);

    let pushed_state = tab.commit_edit_action_state(Some(&pushed_commit));
    assert!(!pushed_state.can_inject);
    assert!(!pushed_state.can_amend);
    assert!(pushed_state
        .inject_disabled_tip
        .is_some_and(|t| t.contains("remote")));
    assert!(pushed_state
        .amend_disabled_tip
        .is_some_and(|t| t.contains("remote")));

    let no_commit_state = tab.commit_edit_action_state(None);
    assert!(!no_commit_state.can_inject);
    assert!(!no_commit_state.can_amend);

    // Merge-blocked commits also disable both buttons with a merge-specific tooltip.
    tab.commit_editability = CommitEditability::Mixed {
        editable: HashSet::from([local_hash.clone()]),
        unpushed: HashSet::from([local_hash.clone(), pushed_hash.clone()]),
    };
    let merge_state = tab.commit_edit_action_state(Some(&pushed_commit));
    assert!(!merge_state.can_inject);
    assert!(!merge_state.can_amend);
    assert!(merge_state
        .inject_disabled_tip
        .is_some_and(|t| t.contains("merge")));
    assert!(merge_state
        .amend_disabled_tip
        .is_some_and(|t| t.contains("merge")));

    // Restore remote-pushed editability and verify rendered toolbar button & context menu clicks.
    tab.commit_editability = CommitEditability::Partitioned {
        editable: HashSet::from([local_hash.clone()]),
        other_reason: CommitEditBlockReason::OnRemote,
    };

    let find_text = |shapes: &[egui::epaint::ClippedShape], predicate: &dyn Fn(&str) -> bool| {
        fn visit(
            shape: &egui::epaint::Shape,
            predicate: &dyn Fn(&str) -> bool,
        ) -> Option<egui::Pos2> {
            match shape {
                egui::epaint::Shape::Text(t) if predicate(t.galley.text()) => {
                    Some(t.pos + t.galley.rect.center().to_vec2())
                }
                egui::epaint::Shape::Vec(v) => v.iter().find_map(|s| visit(s, predicate)),
                _ => None,
            }
        }
        shapes.iter().find_map(|c| visit(&c.shape, predicate))
    };
    let mut preview_h = 200.0;
    let pump = |tab: &mut GitLogTab, preview_h: &mut f32, input: egui::RawInput| {
        ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                tab.show(ui, &palette, 13.0, 0, preview_h, true);
            });
        })
    };
    let click = |tab: &mut GitLogTab,
                 preview_h: &mut f32,
                 pos: egui::Pos2,
                 button: egui::PointerButton| {
        for pressed in [true, false] {
            let input = egui::RawInput {
                events: vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button,
                        pressed,
                        modifiers: Modifiers::NONE,
                    },
                ],
                ..Default::default()
            };
            let _ = pump(tab, preview_h, input);
        }
    };

    // Select the pushed commit (row 1): clicking disabled toolbar buttons does nothing.
    tab.set_selected_row(Some(1));
    let out = pump(&mut tab, &mut preview_h, egui::RawInput::default());
    let inject_pos = find_text(&out.shapes, &|t| t == "Inject (Ctrl+I)")
        .expect("Inject toolbar button should be rendered");
    let amend_pos = find_text(&out.shapes, &|t| t == "Amend msg (Ctrl+M)")
        .expect("Amend msg toolbar button should be rendered");

    for pos in [inject_pos, amend_pos] {
        click(&mut tab, &mut preview_h, pos, egui::PointerButton::Primary);
    }
    assert!(
        tab.inject_prep_rx.is_none(),
        "disabled Inject button must not trigger inject prep on pushed commit"
    );
    assert!(
        tab.amend_modal.is_none(),
        "disabled Amend msg button must not open amend modal on pushed commit"
    );
    assert!(
        tab.status_message.is_none(),
        "disabled toolbar buttons must not fire click handler"
    );

    // Right-click the pushed commit row: its context menu edit items are also disabled.
    let pushed_row_pos = find_text(&out.shapes, &|t| t.contains(&pushed_commit.short_hash))
        .expect("pushed commit row should be rendered");
    click(
        &mut tab,
        &mut preview_h,
        pushed_row_pos,
        egui::PointerButton::Secondary,
    );
    let ctx_menu_out = pump(&mut tab, &mut preview_h, egui::RawInput::default());
    let menu_amend_pos = find_text(
        &ctx_menu_out.shapes,
        &|t| t == "Amend Commit Message... (Ctrl+M)",
    )
    .expect("context menu Amend item should be rendered");
    let menu_inject_pos = find_text(
        &ctx_menu_out.shapes,
        &|t| t == "Inject Local Changes... (Ctrl+I)",
    )
    .expect("context menu Inject item should be rendered");
    for pos in [menu_inject_pos, menu_amend_pos] {
        click(&mut tab, &mut preview_h, pos, egui::PointerButton::Primary);
    }
    assert!(
        tab.inject_prep_rx.is_none(),
        "disabled context menu Inject item must not trigger inject prep on pushed commit"
    );
    assert!(
        tab.amend_modal.is_none(),
        "disabled context menu Amend item must not open amend modal on pushed commit"
    );

    let wait_for_amend_prep = |tab: &mut GitLogTab| {
        let deadline = Instant::now() + Duration::from_secs(15);
        while tab.pending_amend_prepare.is_some() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
            tab.poll_background(&ctx);
        }
        assert!(
            tab.pending_amend_prepare.is_none(),
            "timed out waiting for async amend preparation"
        );
    };

    // Dismiss the context menu; Ctrl+I and Ctrl+M short-circuit on the pushed commit
    // (row 1) without spawning background prep tasks.
    let esc = egui::RawInput {
        events: vec![egui::Event::Key {
            key: Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        }],
        ..Default::default()
    };
    let cmd_key = |key: Key| egui::RawInput {
        events: vec![egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::COMMAND,
        }],
        ..Default::default()
    };
    let _ = pump(&mut tab, &mut preview_h, esc);
    let _ = pump(&mut tab, &mut preview_h, cmd_key(Key::I));
    assert!(tab.inject_prep_rx.is_none());
    assert!(tab
        .status_message
        .as_deref()
        .is_some_and(|m| m.contains("remote")));
    tab.status_message = None;
    let _ = pump(&mut tab, &mut preview_h, cmd_key(Key::M));
    assert!(tab.pending_amend_prepare.is_none());
    assert!(tab.amend_modal.is_none());
    assert!(tab
        .status_message
        .as_deref()
        .is_some_and(|m| m.contains("remote")));
    tab.status_message = None;

    // Select the local commit (row 0): clicking enabled Amend msg button opens amend modal.
    tab.set_selected_row(Some(0));
    let out_local = pump(&mut tab, &mut preview_h, egui::RawInput::default());
    let amend_pos_local = find_text(&out_local.shapes, &|t| t == "Amend msg (Ctrl+M)")
        .expect("Amend msg toolbar button should be rendered");
    click(
        &mut tab,
        &mut preview_h,
        amend_pos_local,
        egui::PointerButton::Primary,
    );
    wait_for_amend_prep(&mut tab);
    assert!(
        tab.amend_modal.is_some(),
        "enabled Amend msg button should open amend modal on local commit"
    );

    // Keyboard shortcuts: Ctrl+M opens Amend modal and Ctrl+I starts Inject prep;
    // unbound Ctrl+J / Ctrl+K do not trigger either action.
    tab.amend_modal = None;
    let _ = pump(&mut tab, &mut preview_h, cmd_key(Key::J));
    assert!(tab.amend_modal.is_none());
    assert!(tab.status_message.is_none());
    let _ = pump(&mut tab, &mut preview_h, cmd_key(Key::K));
    assert!(tab.inject_prep_rx.is_none());
    assert!(tab.inject_modal.is_none());
    assert!(tab.status_message.is_none());

    let _ = pump(&mut tab, &mut preview_h, cmd_key(Key::M));
    wait_for_amend_prep(&mut tab);
    assert!(
        tab.amend_modal.is_some(),
        "Ctrl+M should open amend modal on local commit"
    );
    tab.amend_modal = None;
    let _ = pump(&mut tab, &mut preview_h, cmd_key(Key::I));
    assert!(
        tab.inject_prep_rx.is_some() || tab.inject_modal.is_some(),
        "Ctrl+I should trigger inject preparation on local commit"
    );
    tab.inject_prep_rx = None;
    tab.inject_modal = None;

    // `refresh()` resets editability to `Loading`, and stream `Done` without `Editability`
    // fails closed to `Unknown`.
    tab.amend_modal = None;
    tab.refresh(&ctx);
    assert_eq!(tab.commit_editability, CommitEditability::Loading);
    let (tx_done, rx_done) = std::sync::mpsc::channel();
    tab.load_handle = Some(GitLogStreamHandle::from_receiver(rx_done));
    tx_done.send(GitLogEvent::Done { elapsed_ms: 0.5 }).unwrap();
    tab.poll_background(&ctx);
    assert_eq!(tab.commit_editability, CommitEditability::Unknown);

    // `start_amend_for_row` (Ctrl+M) rejects a merge-blocked commit before opening the modal.
    run_git(work_dir.path(), &["checkout", "-q", "-b", "side", &pushed_hash]);
    std::fs::write(work_dir.path().join("side.txt"), "s\n").unwrap();
    run_git(work_dir.path(), &["add", "side.txt"]);
    run_git(work_dir.path(), &["commit", "-q", "-m", "side"]);
    run_git(work_dir.path(), &["checkout", "-q", "main"]);
    run_git(work_dir.path(), &["merge", "-q", "--no-ff", "side", "-m", "merge"]);
    tab.rows = vec![GitLogRow::Commit(Box::new(local_commit))];
    tab.start_amend_for_row(&ctx, 0, ThemeId::Dark);
    wait_for_amend_prep(&mut tab);
    assert!(tab.amend_modal.is_none());
    assert!(tab
        .status_message
        .as_deref()
        .is_some_and(|m| m.contains("merge commits")));
}

#[test]
fn amend_modal_ime_preedit_blocks_escape_undo_and_apply_shortcuts() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = egui::Context::default();
    let palette = Palette::dark();
    let editor_cfg = AmendEditorConfig {
        font_size: 13.0,
        font_generation: 0,
        view_opts: EditorViewOptions::default(),
        wrap_to_window: true,
    };
    let ext_cfg = noop_external_editor();
    let mut tab = GitLogTab::new(&ctx, 1, dir.path().to_path_buf(), None);
    tab.load_handle = None;
    tab.amend_modal = Some(AmendModalState::new(sample_commit(), "Initial", ThemeId::Dark));

    let run = |tab: &mut GitLogTab, events: Vec<egui::Event>| {
        let _ = ctx.run(
            egui::RawInput {
                events,
                ..Default::default()
            },
            |ctx| {
                tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
            },
        );
    };
    let key = |k: Key, mods: Modifiers| egui::Event::Key {
        key: k,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: mods,
    };

    // Settle focus on EditorPane and make a dirty edit.
    for _ in 0..3 {
        run(&mut tab, vec![]);
    }
    run(&mut tab, vec![egui::Event::Text(" edit".into())]);
    assert!(tab.amend_modal.as_ref().unwrap().editor.buf.is_dirty());
    assert_eq!(
        tab.amend_modal.as_ref().unwrap().editor.buf.rope().to_string(),
        " editInitial"
    );

    // Start IME preedit.
    run(
        &mut tab,
        vec![egui::Event::Ime(egui::ImeEvent::Preedit("にほん".into()))],
    );
    assert!(tab.has_active_ime_preedit());

    // Ctrl+Z and Ctrl+Enter must be suppressed while IME preedit is active.
    run(&mut tab, vec![key(Key::Z, Modifiers::COMMAND)]);
    assert_eq!(
        tab.amend_modal.as_ref().unwrap().editor.buf.rope().to_string(),
        " editInitial",
        "Ctrl+Z must not undo while IME preedit is active"
    );
    assert!(tab.has_active_ime_preedit());

    run(&mut tab, vec![key(Key::Enter, Modifiers::COMMAND)]);
    assert!(
        tab.amend_modal.is_some() && tab.mutation_modal.is_none(),
        "Ctrl+Enter must not apply while IME preedit is active"
    );

    // Cancelling IME composition with Escape + Disabled must keep the Amend modal open
    // without triggering the Discard confirmation dialog and keep editor focus intact.
    run(
        &mut tab,
        vec![
            key(Key::Escape, Modifiers::NONE),
            egui::Event::Ime(egui::ImeEvent::Disabled),
        ],
    );
    let modal = tab
        .amend_modal
        .as_ref()
        .expect("Escape during IME preedit must not dismiss Amend modal");
    assert!(
        !modal.confirm_discard,
        "Escape during IME preedit must not open Discard confirmation dialog"
    );
    assert!(!modal.editor.has_ime_preedit());
    assert!(
        ctx.memory(|m| m.focused().is_some()),
        "EditorPane must retain keyboard focus after cancelling IME preedit with Escape"
    );

    // Pressing Escape again once preedit has cleared triggers Discard confirmation normally.
    run(&mut tab, vec![key(Key::Escape, Modifiers::NONE)]);
    assert!(
        tab.amend_modal.as_ref().unwrap().confirm_discard,
        "Escape after preedit ends should prompt Discard confirmation on dirty draft"
    );
}

#[test]
fn context_menu_copies_full_and_short_commit_hashes_and_escape_preserves_base() {
    use crate::tree_list::test_support::{
        copied_texts, find_text_center, key_input, pointer_button_input,
    };

    let dir = tempfile::tempdir().unwrap();
    let ctx = egui::Context::default();
    crate::fonts::FontState::default().install(&ctx);
    let palette = Palette::dark();

    let full_a = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let full_b = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let commit_a = GitLogCommit {
        full_hash: full_a.into(),
        short_hash: "aaaaaaa".into(),
        date: "2026-12-20 09:00:00".into(),
        author_email: "dev@example.com".into(),
        branches: Vec::new(),
        is_upstream_base: false,
        subject: "First commit".into(),
        graph_display: None,
        occurrence: 0,
    };
    let commit_b = GitLogCommit {
        full_hash: full_b.into(),
        short_hash: "bbbbbbb".into(),
        date: "2026-12-19 09:00:00".into(),
        author_email: "dev@example.com".into(),
        branches: Vec::new(),
        is_upstream_base: false,
        subject: "Second pushed commit".into(),
        graph_display: None,
        occurrence: 0,
    };

    let (tx, rx) = std::sync::mpsc::channel();
    let mut tab = GitLogTab::new_with_stream(
        101,
        dir.path().to_path_buf(),
        None,
        GitLogStreamHandle::from_receiver(rx),
    );
    tx.send(GitLogEvent::Meta {
        android_repo: None,
        main_dirty: true,
        parent_repo: None,
        submodules: Vec::new(),
    })
    .unwrap();
    tx.send(GitLogEvent::CommitsBatch(vec![commit_a, commit_b]))
        .unwrap();
    // Mark commits as pushed (non-rewritable) to ensure hash copy stays enabled.
    tx.send(GitLogEvent::Editability(CommitEditability::Partitioned {
        editable: HashSet::new(),
        other_reason: CommitEditBlockReason::OnRemote,
    }))
    .unwrap();
    tx.send(GitLogEvent::Done { elapsed_ms: 1.0 }).unwrap();
    tab.poll_background(&ctx);

    let mut preview_h = 200.0;
    let pump = |tab: &mut GitLogTab, preview_h: &mut f32, input: egui::RawInput| {
        ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                tab.show(ui, &palette, 13.0, 0, preview_h, true);
            });
        })
    };
    let click = |tab: &mut GitLogTab,
                 preview_h: &mut f32,
                 pos: egui::Pos2,
                 button: egui::PointerButton| {
        let _ = pump(tab, preview_h, pointer_button_input(pos, button, true));
        pump(tab, preview_h, pointer_button_input(pos, button, false))
    };

    // Initial selection is row 0 ([Local changes]); right-clicking [Local changes] opens no menu.
    let initial = pump(&mut tab, &mut preview_h, egui::RawInput::default());
    let local_pos = find_text_center(&initial.shapes, &|t| t.contains("[Local changes]"))
        .expect("[Local changes] row should be rendered");
    let _ = click(
        &mut tab,
        &mut preview_h,
        local_pos,
        egui::PointerButton::Secondary,
    );
    assert!(!tab.is_context_menu_open());

    // Right-click unselected commit_b (row 2) -> selects row 2 and opens context menu.
    let commit_b_pos = find_text_center(&initial.shapes, &|t| t.contains("Second pushed commit"))
        .expect("commit_b row should be rendered");
    let _ = click(
        &mut tab,
        &mut preview_h,
        commit_b_pos,
        egui::PointerButton::Secondary,
    );
    assert_eq!(tab.selected_row, Some(2));
    assert!(tab.is_context_menu_open());

    // Ctrl+R / F5 must be ignored while the context menu is open.
    assert!(tab.load_handle.is_none());
    let _ = pump(
        &mut tab,
        &mut preview_h,
        key_input(Key::R, Modifiers::COMMAND),
    );
    let _ = pump(&mut tab, &mut preview_h, key_input(Key::F5, Modifiers::NONE));
    assert!(
        tab.load_handle.is_none() && tab.is_context_menu_open(),
        "refresh shortcuts must not fire while context menu is open"
    );

    let menu_out = pump(&mut tab, &mut preview_h, egui::RawInput::default());
    let copy_full_pos = find_text_center(&menu_out.shapes, &|t| t == "Copy Commit Hash")
        .expect("Copy Commit Hash item should be rendered");
    let click_full_out = click(
        &mut tab,
        &mut preview_h,
        copy_full_pos,
        egui::PointerButton::Primary,
    );
    assert_eq!(copied_texts(&click_full_out), vec![full_b.to_owned()]);
    assert_eq!(
        tab.status_message.as_deref(),
        Some(format!("Copied commit hash: {full_b}").as_str())
    );
    assert!(!tab.is_context_menu_open());

    // Re-open menu on commit_b and click "Copy Short Hash".
    let _ = click(
        &mut tab,
        &mut preview_h,
        commit_b_pos,
        egui::PointerButton::Secondary,
    );
    let menu_out = pump(&mut tab, &mut preview_h, egui::RawInput::default());
    let copy_short_pos = find_text_center(&menu_out.shapes, &|t| t == "Copy Short Hash")
        .expect("Copy Short Hash item should be rendered");
    let click_short_out = click(
        &mut tab,
        &mut preview_h,
        copy_short_pos,
        egui::PointerButton::Primary,
    );
    assert_eq!(copied_texts(&click_short_out), vec!["bbbbbbb".to_owned()]);
    assert_eq!(
        tab.status_message.as_deref(),
        Some("Copied short hash: bbbbbbb")
    );

    // Inserting a new row above while commit_b's menu is open keeps the menu bound to commit_b.
    let _ = click(
        &mut tab,
        &mut preview_h,
        commit_b_pos,
        egui::PointerButton::Secondary,
    );
    assert!(tab.is_context_menu_open());
    let inserted = GitLogCommit {
        full_hash: "cccccccccccccccccccccccccccccccccccccccc".into(),
        short_hash: "ccccccc".into(),
        date: "2026-12-21 09:00:00".into(),
        author_email: "dev@example.com".into(),
        branches: Vec::new(),
        is_upstream_base: false,
        subject: "Inserted commit".into(),
        graph_display: None,
        occurrence: 0,
    };
    tab.rows.insert(1, GitLogRow::Commit(Box::new(inserted)));
    let shifted_menu = pump(&mut tab, &mut preview_h, egui::RawInput::default());
    assert!(tab.is_context_menu_open());
    let copy_short_pos = find_text_center(&shifted_menu.shapes, &|t| t == "Copy Short Hash")
        .expect("Copy Short Hash item should stay open after row shift");
    let shifted_out = click(
        &mut tab,
        &mut preview_h,
        copy_short_pos,
        egui::PointerButton::Primary,
    );
    assert_eq!(
        copied_texts(&shifted_out),
        vec!["bbbbbbb".to_owned()],
        "open menu must remain bound to commit_b after rows shift above it"
    );

    // Removing the owning row closes egui's menu state so re-adding it does not reopen it.
    let frame = pump(&mut tab, &mut preview_h, egui::RawInput::default());
    let commit_b_pos = find_text_center(&frame.shapes, &|t| t.contains("Second pushed commit"))
        .expect("commit_b row should be rendered");
    let _ = click(
        &mut tab,
        &mut preview_h,
        commit_b_pos,
        egui::PointerButton::Secondary,
    );
    assert!(tab.is_context_menu_open());
    let removed = tab.rows.pop().unwrap();
    let _ = pump(&mut tab, &mut preview_h, egui::RawInput::default());
    assert!(!tab.is_context_menu_open());
    tab.rows.push(removed);
    let _ = pump(&mut tab, &mut preview_h, egui::RawInput::default());
    assert!(
        !tab.is_context_menu_open(),
        "restoring a previously removed row must not spontaneously reopen its old context menu"
    );

    // Pressing Escape while the context menu is open dismisses only the menu, not base_target.
    tab.base_target = Some(DiffTarget::Commit {
        full_hash: full_a.into(),
        short_hash: "aaaaaaa".into(),
    });
    let frame = pump(&mut tab, &mut preview_h, egui::RawInput::default());
    let commit_b_pos = find_text_center(&frame.shapes, &|t| t.contains("Second pushed commit"))
        .expect("commit_b row should be rendered");
    let _ = click(
        &mut tab,
        &mut preview_h,
        commit_b_pos,
        egui::PointerButton::Secondary,
    );
    assert!(tab.is_context_menu_open());
    let _ = pump(
        &mut tab,
        &mut preview_h,
        key_input(Key::Escape, Modifiers::NONE),
    );
    assert!(!tab.is_context_menu_open());
    assert!(
        tab.base_target.is_some(),
        "Escape dismissing context menu must not clear base_target"
    );

    // A second Escape now clears base_target normally.
    let _ = pump(
        &mut tab,
        &mut preview_h,
        key_input(Key::Escape, Modifiers::NONE),
    );
    assert!(tab.base_target.is_none());

    // F10 on [Local changes] (non-commit row 0) does not open a context menu.
    tab.set_selected_row(Some(0));
    let _ = pump(&mut tab, &mut preview_h, egui::RawInput::default());
    let _ = pump(
        &mut tab,
        &mut preview_h,
        key_input(Key::F10, Modifiers::NONE),
    );
    assert!(!tab.is_context_menu_open());

    // F10 on commit_b opens the menu, ArrowDown x2 moves to "Copy Commit Hash", Enter copies it.
    let commit_b_idx = tab
        .rows
        .iter()
        .position(|r| matches!(r, GitLogRow::Commit(c) if c.full_hash == full_b))
        .unwrap();
    tab.set_selected_row(Some(commit_b_idx));
    let _ = pump(&mut tab, &mut preview_h, egui::RawInput::default());
    let _ = pump(
        &mut tab,
        &mut preview_h,
        key_input(Key::F10, Modifiers::NONE),
    );
    assert!(tab.is_context_menu_open());
    // Enabled items on pushed commit_b: [0: Open Diff, 1: Toggle Base, 2: Copy Commit Hash, 3: Copy Short Hash].
    let _ = pump(
        &mut tab,
        &mut preview_h,
        key_input(Key::ArrowDown, Modifiers::NONE),
    );
    let _ = pump(
        &mut tab,
        &mut preview_h,
        key_input(Key::ArrowDown, Modifiers::NONE),
    );
    let enter_out = pump(
        &mut tab,
        &mut preview_h,
        key_input(Key::Enter, Modifiers::NONE),
    );
    assert_eq!(copied_texts(&enter_out), vec![full_b.to_owned()]);
    assert!(!tab.is_context_menu_open());

    // F10 -> ArrowUp wraps to the last enabled item ("Copy Short Hash"), Space activates it.
    let _ = pump(
        &mut tab,
        &mut preview_h,
        key_input(Key::F10, Modifiers::NONE),
    );
    assert!(tab.is_context_menu_open());
    let _ = pump(
        &mut tab,
        &mut preview_h,
        key_input(Key::ArrowUp, Modifiers::NONE),
    );
    let space_out = pump(
        &mut tab,
        &mut preview_h,
        key_input(Key::Space, Modifiers::NONE),
    );
    assert_eq!(copied_texts(&space_out), vec!["bbbbbbb".to_owned()]);
    assert!(!tab.is_context_menu_open());

    // Pressing F10 while the context menu is open toggles it closed.
    let _ = pump(
        &mut tab,
        &mut preview_h,
        key_input(Key::F10, Modifiers::NONE),
    );
    assert!(tab.is_context_menu_open());
    let _ = pump(
        &mut tab,
        &mut preview_h,
        key_input(Key::F10, Modifiers::NONE),
    );
    assert!(!tab.is_context_menu_open());
}

#[test]
fn space_toggles_base_and_tab_moves_focus_freely_in_git_log_view() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = egui::Context::default();
    crate::fonts::FontState::default().install(&ctx);
    let palette = Palette::dark();

    // Populate 20 commits so any accidental per-row Tab focus stops would blow past
    // the short cycle bound below.
    let commits: Vec<GitLogCommit> = (0..20)
        .map(|i| GitLogCommit {
            full_hash: format!("{i:040x}"),
            short_hash: format!("{i:07x}"),
            subject: format!("Commit {i}"),
            is_upstream_base: i > 0,
            ..sample_commit()
        })
        .collect();

    let (tx, rx) = std::sync::mpsc::channel();
    let mut tab = GitLogTab::new_with_stream(
        99,
        dir.path().to_path_buf(),
        None,
        GitLogStreamHandle::from_receiver(rx),
    );
    tx.send(GitLogEvent::CommitsBatch(commits)).unwrap();
    tx.send(GitLogEvent::Meta {
        android_repo: None,
        main_dirty: false,
        parent_repo: None,
        submodules: Vec::new(),
    })
    .unwrap();
    tx.send(GitLogEvent::Done { elapsed_ms: 1.0 }).unwrap();

    let mut preview_h = 200.0;
    let pump = |tab: &mut GitLogTab, preview_h: &mut f32, events: Vec<egui::Event>| {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(900.0, 600.0),
            )),
            events,
            focused: true,
            ..Default::default()
        };
        ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let _ = tab.show(ui, &palette, 13.0, 0, preview_h, true);
            });
        })
    };
    let key_evt = |key: Key, modifiers: Modifiers| egui::Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers,
    };

    // Initial frames populate commits and focus the log list.
    pump(&mut tab, &mut preview_h, vec![]);
    pump(&mut tab, &mut preview_h, vec![]);
    let list_focus_id = tab.id.with("log_list_focus");
    assert_eq!(tab.rows.len(), 20);
    assert_eq!(ctx.memory(|m| m.focused()), Some(list_focus_id));
    assert_eq!(tab.base_target, None);

    // Space toggles base commit on and off; ArrowRight does not leak focus to the scrollbar.
    pump(&mut tab, &mut preview_h, vec![key_evt(Key::Space, Modifiers::NONE)]);
    assert!(tab.base_target.is_some());
    pump(&mut tab, &mut preview_h, vec![key_evt(Key::ArrowRight, Modifiers::NONE)]);
    assert_eq!(ctx.memory(|m| m.focused()), Some(list_focus_id));
    pump(&mut tab, &mut preview_h, vec![key_evt(Key::Space, Modifiers::NONE)]);
    assert_eq!(tab.base_target, None);

    // Tab leaves the commit list (last focus stop in the pass) and requests a repaint
    // so the first toolbar control receives focus on the follow-up pass without toggling base.
    let tab_out = pump(&mut tab, &mut preview_h, vec![key_evt(Key::Tab, Modifiers::NONE)]);
    assert_eq!(tab.base_target, None);
    assert!(
        tab_out
            .viewport_output
            .values()
            .any(|v| v.repaint_delay.is_zero()),
        "Tab leaving log_list_focus should schedule an immediate repaint"
    );
    pump(&mut tab, &mut preview_h, vec![]);
    let toolbar_focus = ctx.memory(|m| m.focused());
    assert!(
        toolbar_focus.is_some() && toolbar_focus != Some(list_focus_id),
        "Tab must advance focus onto a toolbar control, got {toolbar_focus:?}"
    );

    // Pressing Escape while a toolbar control is focused blurs it back to the commit list
    // without clearing an existing base commit and requests a repaint so the focus lock
    // activates before the next arrow key; a second Escape then clears base.
    tab.base_target = Some(DiffTarget::Commit {
        full_hash: format!("{:040x}", 0),
        short_hash: format!("{:07x}", 0),
    });
    let esc_blur_out = pump(&mut tab, &mut preview_h, vec![key_evt(Key::Escape, Modifiers::NONE)]);
    assert_eq!(ctx.memory(|m| m.focused()), Some(list_focus_id));
    assert!(
        esc_blur_out
            .viewport_output
            .values()
            .any(|v| v.repaint_delay.is_zero()),
        "Regaining log_list_focus via Escape must schedule an immediate repaint"
    );
    assert!(
        tab.base_target.is_some(),
        "Escape blurring a toolbar control must not clear base_target"
    );
    // Run the scheduled repaint so the focus lock activates, then confirm ArrowDown
    // advances selection without losing focus from `list_focus_id`.
    pump(&mut tab, &mut preview_h, vec![]);
    let sel_before_down = tab.selected_row;
    pump(&mut tab, &mut preview_h, vec![key_evt(Key::ArrowDown, Modifiers::NONE)]);
    assert_eq!(ctx.memory(|m| m.focused()), Some(list_focus_id));
    assert_ne!(tab.selected_row, sel_before_down);
    pump(&mut tab, &mut preview_h, vec![key_evt(Key::Escape, Modifiers::NONE)]);
    assert_eq!(tab.base_target, None);
    assert_eq!(ctx.memory(|m| m.focused()), Some(list_focus_id));

    // Full Tab cycle from `list_focus_id` returns in <= 8 steps (well below the 20
    // commit rows), proving individual commit rows are not Tab focus stops.
    pump(&mut tab, &mut preview_h, vec![key_evt(Key::Tab, Modifiers::NONE)]);
    pump(&mut tab, &mut preview_h, vec![]);
    let mut returned_to_list = false;
    let mut visited = vec![ctx.memory(|m| m.focused())];
    for _ in 0..8 {
        let step_out = pump(&mut tab, &mut preview_h, vec![key_evt(Key::Tab, Modifiers::NONE)]);
        let f = ctx.memory(|m| m.focused());
        visited.push(f);
        if f == Some(list_focus_id) {
            assert!(
                step_out
                    .viewport_output
                    .values()
                    .any(|v| v.repaint_delay.is_zero()),
                "Tab landing on log_list_focus must schedule an immediate repaint"
            );
            returned_to_list = true;
            break;
        }
    }
    assert!(
        returned_to_list,
        "Tab must cycle back to log_list_focus ({list_focus_id:?}) without stopping on rows; visited={visited:?}"
    );
    assert_eq!(tab.rows.len(), 20);
    // Run the scheduled repaint so `set_focus_lock_filter` activates after Tab return.
    pump(&mut tab, &mut preview_h, vec![]);

    // Shift+Tab from the commit list moves focus to the preceding control (preview pane),
    // and Space while that control holds focus does not toggle the commit list base.
    let shift_out = pump(&mut tab, &mut preview_h, vec![key_evt(Key::Tab, Modifiers::SHIFT)]);
    assert!(
        shift_out
            .viewport_output
            .values()
            .any(|v| v.repaint_delay.is_zero()),
        "Shift+Tab leaving log_list_focus should schedule an immediate repaint"
    );
    pump(&mut tab, &mut preview_h, vec![]);
    let shift_tab_focus = ctx.memory(|m| m.focused());
    assert!(
        shift_tab_focus.is_some() && shift_tab_focus != Some(list_focus_id),
        "Shift+Tab must move focus off log_list_focus, got {shift_tab_focus:?}"
    );
    pump(&mut tab, &mut preview_h, vec![key_evt(Key::Space, Modifiers::NONE)]);
    assert_eq!(tab.base_target, None);
    assert_eq!(tab.rows.len(), 20);

    // Right-clicking a commit row opens its context menu and keeps menu focus locked
    // instead of stealing focus back to `list_focus_id`.
    let frame = pump(&mut tab, &mut preview_h, vec![]);
    let row_pos = crate::tree_list::test_support::find_text_center(&frame.shapes, &|t| {
        t.contains("Commit 0")
    })
    .expect("Commit 0 row should be rendered");
    pump(
        &mut tab,
        &mut preview_h,
        vec![
            egui::Event::PointerMoved(row_pos),
            egui::Event::PointerButton {
                pos: row_pos,
                button: egui::PointerButton::Secondary,
                pressed: true,
                modifiers: Modifiers::NONE,
            },
        ],
    );
    pump(
        &mut tab,
        &mut preview_h,
        vec![
            egui::Event::PointerMoved(row_pos),
            egui::Event::PointerButton {
                pos: row_pos,
                button: egui::PointerButton::Secondary,
                pressed: false,
                modifiers: Modifiers::NONE,
            },
        ],
    );
    assert!(tab.is_context_menu_open());
    assert_ne!(
        ctx.memory(|m| m.focused()),
        Some(list_focus_id),
        "Right-click context menu must keep its own focus lock instead of list_focus_id"
    );
}

#[test]
fn preview_splitter_is_draggable_when_commit_list_scrolls_horizontally() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = egui::Context::default();
    crate::fonts::FontState::default().install(&ctx);
    let palette = Palette::dark();

    let (tx, rx) = std::sync::mpsc::channel();
    let mut tab = GitLogTab::new_with_stream(
        102,
        dir.path().to_path_buf(),
        None,
        GitLogStreamHandle::from_receiver(rx),
    );
    tx.send(GitLogEvent::Meta {
        android_repo: None,
        main_dirty: false,
        parent_repo: None,
        submodules: Vec::new(),
    })
    .unwrap();
    let commits = (0..60)
        .map(|i| GitLogCommit {
            full_hash: format!("{i:040x}"),
            short_hash: format!("{i:07x}"),
            subject: format!("Subject {i} {}", "wide ".repeat(60)),
            ..sample_commit()
        })
        .collect();
    tx.send(GitLogEvent::CommitsBatch(commits)).unwrap();
    tx.send(GitLogEvent::Done { elapsed_ms: 1.0 }).unwrap();

    let panel_id = tab.id.with("preview_panel");
    let mut preview_h = 200.0;
    crate::tree_list::test_support::assert_splitter_and_scroll_bar_draggable(
        &ctx,
        panel_id,
        "Subject 0 ",
        |input| {
            ctx.run(input, |ctx| {
                CentralPanel::default().show(ctx, |ui| {
                    tab.show(ui, &palette, 13.0, 0, &mut preview_h, true);
                });
            })
        },
    );

    // The list keeps its minimum height, less the margin reserved for grabbing the splitter,
    // both after dragging the splitter to the top and when the window gets shorter.
    let min_viewport_h = 32.0 - ctx.style().interaction.resize_grab_radius_side;
    assert!((tab.viewport_h - min_viewport_h).abs() <= 1.0, "{}", tab.viewport_h);
    for _ in 0..3 {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(400.0, 170.0),
            )),
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| {
            CentralPanel::default().show(ctx, |ui| {
                tab.show(ui, &palette, 13.0, 0, &mut preview_h, true);
            });
        });
    }
    assert!((tab.viewport_h - min_viewport_h).abs() <= 1.0, "{}", tab.viewport_h);
}

#[test]
fn ansi_to_layout_job_handles_mid_sgr_truncation_before_reset() {
    let palette = Palette::dark();
    let font = FontId::monospace(12.0);
    let job = ansi_to_layout_job(
        "\x1b[31mred\x1b[32\x1b[m\n... [preview truncated] ...",
        &font,
        &palette,
    );
    assert_eq!(job.text, "red\n... [preview truncated] ...");
    assert_eq!(job.sections[0].format.color, palette.status_deleted);
    assert_eq!(job.sections[1].format.color, palette.editor_text);

    let bare = ansi_to_layout_job("\x1b[32\x1b[m\nok", &font, &palette);
    assert_eq!(bare.text, "\nok");
    assert_eq!(bare.sections[0].format.color, palette.editor_text);
}

#[test]
fn amend_modal_clears_transient_read_error_when_unchanged_file_reads_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = egui::Context::default();
    let palette = Palette::dark();
    let editor_cfg = AmendEditorConfig {
        font_size: 13.0,
        font_generation: 0,
        view_opts: EditorViewOptions::default(),
        wrap_to_window: true,
    };
    let ext_cfg = noop_external_editor();

    let mut state = AmendModalState::new(sample_commit(), "Valid message\n", ThemeId::Dark);
    state.open_in_external_editor(&ext_cfg);

    // Simulate a transient open/read error where `disk_stamp` and on-disk bytes
    // remain identical to the previously captured valid UTF-8 content.
    let err_msg = "Failed to read external editor file: transient I/O error".to_owned();
    state.external_file.as_mut().unwrap().last_read_error = Some(err_msg.clone());
    state.notice = Some((err_msg, true));

    assert_eq!(
        state.sync_from_external_file(true),
        ExternalSyncOutcome::Unchanged
    );
    assert!(
        state.external_read_error().is_none(),
        "clean read of unchanged valid UTF-8 should clear a transient read error"
    );
    assert!(state.notice.is_none());

    // Confirm Apply (Ctrl+Enter) is unblocked after recovery.
    let mut tab = GitLogTab::new(&ctx, 201, dir.path().to_path_buf(), None);
    tab.load_handle = None;
    tab.amend_modal = Some(state);
    let ctrl_enter = egui::RawInput {
        events: vec![egui::Event::Key {
            key: Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::COMMAND,
        }],
        ..Default::default()
    };
    let _ = ctx.run(ctrl_enter, |ctx| {
        tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
    });
    assert!(tab.amend_modal.is_none());
    assert!(tab.mutation_modal.is_some());
}

#[test]
fn poll_mutation_deduplicates_per_pass_and_drains_finished_past_frame_cap() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = egui::Context::default();
    let mut tab = GitLogTab::new(&ctx, 202, dir.path().to_path_buf(), None);
    tab.load_handle = None;

    let (tx, rx) = std::sync::mpsc::channel();
    tab.start_mutation(
        "Test".into(),
        "Running...".into(),
        GitLogMutationHandle::from_parts(rx, Arc::new(crate::git_vcs::LfsCancelToken::new())),
    );
    tx.send(GitLogMutationEvent::Output("first\n".into())).unwrap();
    let _ = ctx.run(egui::RawInput::default(), |ctx| {
        tab.poll_mutation_for_frame(ctx);
        assert_eq!(tab.mutation_modal.as_ref().unwrap().log, "first\n");
        tx.send(GitLogMutationEvent::Output("second\n".into())).unwrap();
        tab.poll_mutation_for_frame(ctx);
        assert_eq!(
            tab.mutation_modal.as_ref().unwrap().log,
            "first\n",
            "second poll in the same egui pass should be skipped"
        );
    });
    let _ = ctx.run(egui::RawInput::default(), |ctx| {
        tab.poll_mutation_for_frame(ctx);
    });
    assert_eq!(tab.mutation_modal.as_ref().unwrap().log, "first\nsecond\n");

    for _ in 0..612 {
        tx.send(GitLogMutationEvent::Output("x\n".into())).unwrap();
    }
    tx.send(GitLogMutationEvent::Finished(
        GitLogMutationOutcome::Succeeded {
            summary: "all done".into(),
            has_warnings: false,
        },
    ))
    .unwrap();
    tab.poll_mutation(&ctx);
    assert!(
        tab.mutation_modal.is_none(),
        "close-check drain must reach Finished queued behind >512 Output events"
    );
    assert_eq!(tab.status_message.as_deref(), Some("all done"));
}

#[test]
fn refresh_preserves_scroll_while_loading_and_scrolls_restored_row_into_view() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = egui::Context::default();
    crate::fonts::FontState::default().install(&ctx);
    let palette = Palette::dark();

    let commits: Vec<GitLogCommit> = (0..100)
        .map(|i| GitLogCommit {
            full_hash: format!("{i:040x}"),
            short_hash: format!("{i:07x}"),
            subject: format!("Commit {i}"),
            ..sample_commit()
        })
        .collect();

    let (tx, rx) = std::sync::mpsc::channel();
    let mut tab = GitLogTab::new_with_stream(
        203,
        dir.path().to_path_buf(),
        None,
        GitLogStreamHandle::from_receiver(rx),
    );
    tx.send(GitLogEvent::CommitsBatch(commits.clone())).unwrap();
    tx.send(GitLogEvent::Done { elapsed_ms: 1.0 }).unwrap();

    let mut preview_h = 200.0;
    let pump = |tab: &mut GitLogTab, preview_h: &mut f32| {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 500.0),
            )),
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| {
            CentralPanel::default().show(ctx, |ui| {
                let _ = tab.show(ui, &palette, 13.0, 0, preview_h, true);
            });
        });
    };

    pump(&mut tab, &mut preview_h);
    tab.set_selected_row(Some(60));
    tab.pending_scroll_to = Some(800.0);
    pump(&mut tab, &mut preview_h);
    let saved_scroll = tab.scroll_y;
    assert!(saved_scroll > 0.0);

    // During refresh while rows are still empty, scroll_y is not overwritten with 0.0.
    tab.refresh(&ctx);
    let (tx2, rx2) = std::sync::mpsc::channel();
    tab.load_handle = Some(GitLogStreamHandle::from_receiver(rx2));
    pump(&mut tab, &mut preview_h);
    assert!(tab.rows.is_empty());
    assert!(
        tab.scroll_y > 0.0,
        "scroll_y should remain preserved while reloading empty rows"
    );

    // Once commits arrive and restore row 60, the list scrolls row 60 into view.
    tx2.send(GitLogEvent::CommitsBatch(commits)).unwrap();
    tx2.send(GitLogEvent::Done { elapsed_ms: 1.0 }).unwrap();
    pump(&mut tab, &mut preview_h);
    pump(&mut tab, &mut preview_h);
    assert_eq!(tab.selected_row, Some(60));
    let stride = tab.last_row_stride.unwrap();
    let row_top = 60.0 * stride;
    let row_bottom = row_top + stride;
    assert!(
        row_top >= tab.scroll_y - 1.0 && row_bottom <= tab.scroll_y + tab.viewport_h + 1.0,
        "restored row 60 ({row_top}..{row_bottom}) should be visible in {}..{}",
        tab.scroll_y,
        tab.scroll_y + tab.viewport_h
    );
}

#[test]
fn activate_row_builds_diff_request_asynchronously() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .current_dir(root)
            .env("GIT_AUTHOR_NAME", "Tester")
            .env("GIT_AUTHOR_EMAIL", "tester@example.com")
            .env("GIT_COMMITTER_NAME", "Tester")
            .env("GIT_COMMITTER_EMAIL", "tester@example.com")
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success());
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    git(&["init", "-q"]);
    std::fs::write(root.join("a.txt"), "hello\n").unwrap();
    git(&["add", "a.txt"]);
    git(&["commit", "-q", "-m", "init"]);
    let head = git(&["rev-parse", "HEAD"]);

    let ctx = egui::Context::default();
    crate::fonts::FontState::default().install(&ctx);
    let palette = Palette::dark();
    let mut tab = GitLogTab::new(&ctx, 204, root.to_path_buf(), None);
    tab.load_handle = None;
    tab.rows = vec![GitLogRow::Commit(Box::new(GitLogCommit {
        full_hash: head.clone(),
        short_hash: head[..7].to_owned(),
        ..sample_commit()
    }))];

    assert!(tab.activate_row(&ctx, 0).is_none());
    assert!(tab.pending_diff_open.is_some());

    let deadline = Instant::now() + Duration::from_secs(15);
    while tab.pending_diff_open.is_some() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
        tab.poll_background(&ctx);
    }
    assert!(tab.pending_diff_open.is_none());

    let mut preview_h = 200.0;
    let mut opened = None;
    let _ = ctx.run(egui::RawInput::default(), |ctx| {
        CentralPanel::default().show(ctx, |ui| {
            opened = tab.show(ui, &palette, 13.0, 0, &mut preview_h, true);
        });
    });
    let GitLogAction::OpenDiff(diff) =
        opened.expect("completed background diff request should be emitted by show()")
    else {
        panic!("expected OpenDiff action from show()");
    };
    assert_eq!(
        std::fs::canonicalize(diff.request.repo_root).unwrap(),
        std::fs::canonicalize(root).unwrap()
    );
}

#[test]
fn inject_modal_virtualizes_debounces_and_respects_list_focus_with_submodule_picker() {
    use crate::git_log::{DirtyFileItem, PreparedInjectData};

    let dir = tempfile::tempdir().unwrap();
    let ctx = egui::Context::default();
    crate::fonts::FontState::default().install(&ctx);
    let palette = Palette::dark();
    let editor_cfg = AmendEditorConfig {
        font_size: 13.0,
        font_generation: 0,
        view_opts: EditorViewOptions::default(),
        wrap_to_window: true,
    };
    let ext_cfg = noop_external_editor();
    let mut tab = GitLogTab::new(&ctx, 205, dir.path().to_path_buf(), None);
    tab.load_handle = None;

    let files: Vec<DirtyFileItem> = (0..500)
        .map(|i| DirtyFileItem {
            status_xy: "??".into(),
            path: PathBuf::from(format!("file_{i:03}.txt")),
            orig_path: None,
            is_untracked: true,
        })
        .collect();
    let injectable = vec![true; files.len()];
    tab.inject_modal = Some(InjectModalState::new(PreparedInjectData {
        commit: sample_commit(),
        files,
        injectable,
    }));

    let key_evt = |key: Key| egui::Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::NONE,
    };
    let run_with_other_btn = |tab: &mut GitLogTab,
                              events: Vec<egui::Event>,
                              focus_other: bool|
     -> (Id, bool) {
        let mut other_id = Id::new("unset");
        let mut other_clicked = false;
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(900.0, 700.0),
            )),
            events,
            focused: true,
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| {
            // Render modal before the auxiliary button so keys consumed by the modal
            // cannot reach the button, verifying non-list focus yields Space/Enter.
            tab.show_modal(ctx, &palette, 13.0, editor_cfg, &ext_cfg);
            CentralPanel::default().show(ctx, |ui| {
                let resp = ui.button("ExternalAction");
                other_id = resp.id;
                if focus_other {
                    resp.request_focus();
                }
                other_clicked = resp.clicked();
            });
        });
        (other_id, other_clicked)
    };

    // Settle initial focus and arm `inject_files_focus`'s lock filter after the new
    // Window's sizing pass and focus-lock repaint.
    for _ in 0..3 {
        run_with_other_btn(&mut tab, vec![], false);
    }
    let inject_focus_id = tab.id.with("inject_files_focus");
    assert_eq!(ctx.memory(|m| m.focused()), Some(inject_focus_id));
    assert_eq!(tab.inject_modal.as_ref().unwrap().preview_generation, 1);

    // ArrowDown debounces the preview instead of spawning immediately; Space toggles.
    run_with_other_btn(&mut tab, vec![key_evt(Key::ArrowDown)], false);
    {
        let modal = tab.inject_modal.as_ref().unwrap();
        assert_eq!(modal.selected_idx, 1);
        assert_eq!(modal.preview_generation, 1);
        assert!(modal.preview_debounce.is_some());
    }
    let focused_after_down = ctx.memory(|m| m.focused());
    std::thread::sleep(PREVIEW_DEBOUNCE + Duration::from_millis(10));
    run_with_other_btn(&mut tab, vec![key_evt(Key::Space)], false);
    {
        let modal = tab.inject_modal.as_mut().unwrap();
        assert_eq!(modal.preview_generation, 2);
        assert!(
            modal.checked[1],
            "inject={inject_focus_id:?} after_down={focused_after_down:?} after_space={:?} sel={}",
            ctx.memory(|m| m.focused()),
            modal.selected_idx
        );
        assert_eq!(modal.checked_count, 1);
        modal.select_all();
        assert_eq!(modal.checked_count, 500);
        modal.select_none();
        assert_eq!(modal.checked_count, 0);
    }

    // End jumps to the last virtualized row and scrolls the list down.
    run_with_other_btn(&mut tab, vec![key_evt(Key::End)], false);
    assert_eq!(tab.inject_modal.as_ref().unwrap().selected_idx, 499);
    assert!(tab.inject_modal.as_ref().unwrap().scroll_y > 0.0);

    // Tab leaves the inject list focus lock (`tab: false`).
    run_with_other_btn(&mut tab, vec![key_evt(Key::Tab)], false);
    run_with_other_btn(&mut tab, vec![], false);
    assert_ne!(ctx.memory(|m| m.focused()), Some(inject_focus_id));

    // When another button holds focus, Space activates that button without toggling row 499.
    let (other_id, _) = run_with_other_btn(&mut tab, vec![], true);
    assert_eq!(ctx.memory(|m| m.focused()), Some(other_id));
    let (_, clicked) = run_with_other_btn(&mut tab, vec![key_evt(Key::Space)], false);
    assert!(clicked);
    assert!(!tab.inject_modal.as_ref().unwrap().checked[499]);
    tab.inject_modal = None;

    // Submodule picker yields Enter when another button holds focus.
    tab.submodules = vec![SubmoduleInfo {
        rel_path: PathBuf::from("libs/alpha"),
        abs_path: dir.path().join("libs/alpha"),
        dirty: false,
    }];
    tab.submodule_picker = Some(SubmodulePickerState {
        selected: 0,
        request_focus: true,
    });
    run_with_other_btn(&mut tab, vec![], false);
    run_with_other_btn(&mut tab, vec![], false);
    let sub_focus_id = tab.id.with("submodule_picker_focus");
    assert_eq!(ctx.memory(|m| m.focused()), Some(sub_focus_id));
    let (other_id2, _) = run_with_other_btn(&mut tab, vec![], true);
    assert_eq!(ctx.memory(|m| m.focused()), Some(other_id2));
    let (_, enter_clicked) = run_with_other_btn(&mut tab, vec![key_evt(Key::Enter)], false);
    assert!(enter_clicked);
    assert!(
        tab.submodule_picker.is_some(),
        "Enter on a focused button must not activate the submodule picker list"
    );
}

#[test]
fn git_log_toolbar_wraps_and_toast_never_overlaps_controls() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = egui::Context::default();
    let palette = Palette::for_theme(crate::theme::ThemeId::Light);
    let mut tab = GitLogTab::new(&ctx, 206, dir.path().to_path_buf(), None);
    tab.load_handle = None;
    tab.commit_count = 42;
    tab.elapsed_ms = 3.2;
    tab.base_target = Some(DiffTarget::Commit {
        full_hash: "1234567890abcdef".into(),
        short_hash: "1234567".into(),
    });
    tab.set_status_message("Copied commit hash: 1234567890abcdef");

    let mut saw_inline = false;
    let mut saw_wrapped = false;
    for width_i in (360..=1500).step_by(40) {
        let width = width_i as f32;
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(width, 500.0),
            )),
            time: Some(1.0),
            ..Default::default()
        };
        let out = crate::status_ui::run_with_toast_pass(
            &ctx,
            input,
            || true,
            |ctx| {
                CentralPanel::default().show(ctx, |ui| {
                    let anchor = ui.available_rect_before_wrap();
                    tab.show_toolbar(ui, &palette);
                    tab.show_toast(ui, anchor, &palette);
                });
            },
        );
        let texts = crate::status_ui::collect_rendered_text_rects(&out.shapes);
        crate::status_ui::assert_no_text_overlap_or_overflow(&texts, width, "git_log_toolbar");
        assert!(
            texts
                .iter()
                .any(|(t, _)| t.contains("Copied commit hash: 1234567890abcdef")),
            "width={width}: expected toast text"
        );
        let refresh_rect = texts
            .iter()
            .find(|(t, _)| t == "Refresh (F5)")
            .map(|(_, r)| *r)
            .unwrap();
        let count_rect = texts
            .iter()
            .find(|(t, _)| t.contains("42 commits (3.2 ms)"))
            .map(|(_, r)| *r)
            .unwrap();
        if (count_rect.center().y - refresh_rect.center().y).abs() < 4.0 {
            saw_inline = true;
        } else {
            saw_wrapped = true;
        }
    }
    assert!(
        saw_inline && saw_wrapped,
        "expected both inline and wrapped layouts: inline={saw_inline}, wrapped={saw_wrapped}"
    );
}

#[test]
fn graph_row_layout_preserves_ansi_colors_inserts_base_after_graph_prefix_and_escapes_subject() {
    let ctx = egui::Context::default();
    crate::fonts::FontState::default().install(&ctx);
    let palette = Palette::dark();
    let commit = GitLogCommit {
        author_email: "dev\x1b[31m@example.com".into(),
        is_upstream_base: true,
        graph_display: Some(Box::new(crate::git_log::GitLogGraphDisplay {
            graph_prefix: "\x1b[31m|\x1b[m * ".into(),
            styled_decorations: " \x1b[32m(main)\x1b[m".into(),
        })),
        subject: "literal \x1b[31mnot-ansi\x1b[m".into(),
        ..sample_commit()
    };
    let row = GitLogRow::Commit(Box::new(commit));
    let connector = GitLogRow::GraphConnector {
        line_index: 0,
        ansi_text: "\x1b[31m|\x1b[m\x1b[32m\\\x1b[m  ".into(),
    };

    let _ = ctx.run(egui::RawInput::default(), |ctx| {
        CentralPanel::default().show(ctx, |ui| {
            let metrics = tree_font_metrics(ui, 13.0);
            assert_ne!(metrics.mono, metrics.primary);
            let job = ansi::build_row_layout_job(&row, true, &palette, &metrics);
            assert_eq!(
                job.text,
                "| * [BASE] 0123456 [2026-12-18 18:00:00] <dev\x1b[31m@example.com> (main) (upstream-base) literal \x1b[31mnot-ansi\x1b[m",
                "graph row should keep BASE after graph prefix, render upstream-base, and keep email/subject escapes literal"
            );
            assert_eq!(job.sections[0].format.color, palette.status_deleted);
            // Graph prefix, `[BASE]`, hash, and timestamp use monospace; email, refs,
            // upstream-base, and subject use the tree primary font, matching standard mode.
            let mono_prefix_len = "| * [BASE] 0123456 [2026-12-18 18:00:00] ".len();
            for sec in &job.sections {
                if sec.byte_range.start < mono_prefix_len {
                    assert!(sec.byte_range.end <= mono_prefix_len);
                    assert_eq!(sec.format.font_id, metrics.mono);
                } else {
                    assert_eq!(sec.format.font_id, metrics.primary);
                }
            }
            let email_sec = job
                .sections
                .iter()
                .find(|s| &job.text[s.byte_range.clone()] == "<dev\x1b[31m@example.com>")
                .expect("email section must remain literal and unsplit by ANSI escape");
            assert_eq!(email_sec.format.color, palette.muted);
            let upstream_sec = job
                .sections
                .iter()
                .find(|s| &job.text[s.byte_range.clone()] == "upstream-base")
                .expect("upstream-base badge should render in Graph mode");
            assert_eq!(upstream_sec.format.color, palette.status_error);
            assert_eq!(job.sections.last().unwrap().format.color, palette.editor_text);

            // Standard commit rows share the same mono-to-primary split right before `<email>`,
            // wrap refs in `(...)`, and color remote refs red (`palette.status_deleted`).
            let std_row = GitLogRow::Commit(Box::new(GitLogCommit {
                branches: vec![
                    crate::git_log::GitLogBranch {
                        name: "feature/local".into(),
                        kind: crate::git_log::GitLogBranchKind::Local,
                    },
                    crate::git_log::GitLogBranch {
                        name: "origin/main".into(),
                        kind: crate::git_log::GitLogBranchKind::Remote,
                    },
                ],
                is_upstream_base: true,
                ..sample_commit()
            }));
            let std_job = ansi::build_row_layout_job(&std_row, true, &palette, &metrics);
            assert!(!std_job.sections.is_empty());
            assert_eq!(
                std_job.text,
                "[BASE] 0123456 [2026-12-18 18:00:00] <dev@example.com> (feature/local, origin/main, upstream-base) Initial subject"
            );
            let local_sec = std_job
                .sections
                .iter()
                .find(|s| &std_job.text[s.byte_range.clone()] == "feature/local")
                .expect("local branch section");
            assert_eq!(local_sec.format.color, palette.status_added);
            let remote_sec = std_job
                .sections
                .iter()
                .find(|s| &std_job.text[s.byte_range.clone()] == "origin/main")
                .expect("remote branch section");
            assert_eq!(remote_sec.format.color, palette.status_deleted);
            let std_mono_len = "[BASE] 0123456 [2026-12-18 18:00:00] ".len();
            for sec in &std_job.sections {
                if sec.byte_range.start < std_mono_len {
                    assert!(sec.byte_range.end <= std_mono_len);
                    assert_eq!(sec.format.font_id, metrics.mono);
                } else {
                    assert_eq!(sec.format.font_id, metrics.primary);
                }
            }

            let conn_job = ansi::build_row_layout_job(&connector, false, &palette, &metrics);
            assert_eq!(conn_job.text, "|\\  ");
            assert_eq!(conn_job.sections[0].format.color, palette.status_deleted);
            assert_eq!(conn_job.sections[1].format.color, palette.status_added);
            assert!(conn_job
                .sections
                .iter()
                .all(|sec| sec.format.font_id == metrics.mono));
        });
    });
}

#[test]
fn step_selectable_row_skips_graph_connectors_for_all_navigation_keys() {
    let c = |n: usize| {
        GitLogRow::Commit(Box::new(GitLogCommit {
            full_hash: format!("{n:040x}"),
            short_hash: format!("{n:07x}"),
            ..sample_commit()
        }))
    };
    let conn = |idx: usize| GitLogRow::GraphConnector {
        line_index: idx,
        ansi_text: "|\\".into(),
    };
    let rows = vec![c(0), conn(0), conn(1), c(1), conn(2), c(2), conn(3)];

    assert_eq!(step_selectable_row(&rows, Some(0), 2, LogListNav::Down), Some(3));
    assert_eq!(step_selectable_row(&rows, Some(3), 2, LogListNav::Down), Some(5));
    assert_eq!(step_selectable_row(&rows, Some(5), 2, LogListNav::Down), Some(5));
    assert_eq!(step_selectable_row(&rows, Some(5), 2, LogListNav::Up), Some(3));
    assert_eq!(step_selectable_row(&rows, Some(3), 2, LogListNav::Up), Some(0));
    assert_eq!(step_selectable_row(&rows, Some(0), 2, LogListNav::Up), Some(0));
    assert_eq!(step_selectable_row(&rows, Some(0), 2, LogListNav::PageDown), Some(3));
    assert_eq!(step_selectable_row(&rows, Some(5), 2, LogListNav::PageDown), Some(5));
    assert_eq!(step_selectable_row(&rows, Some(5), 1, LogListNav::PageUp), Some(3));
    assert_eq!(step_selectable_row(&rows, Some(5), 2, LogListNav::Home), Some(0));
    assert_eq!(step_selectable_row(&rows, Some(0), 2, LogListNav::End), Some(5));

    // Out-of-bounds or connector-pointed `selected` normalizes without panicking.
    assert_eq!(step_selectable_row(&rows, Some(100), 2, LogListNav::PageUp), Some(0));
    assert_eq!(step_selectable_row(&rows, Some(usize::MAX), 2, LogListNav::Down), Some(0));
    assert_eq!(step_selectable_row(&rows, Some(6), 2, LogListNav::Down), Some(0));
    assert_eq!(step_selectable_row(&rows, Some(6), 2, LogListNav::Up), Some(5));
}

#[test]
fn graph_mode_toggle_via_ctrl_g_and_checkbox_reloads_branches_and_blocks_non_head_edits() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let run_git = |args: &[&str]| -> String {
        let out = std::process::Command::new("git")
            .current_dir(root)
            .env("GIT_AUTHOR_NAME", "Tester")
            .env("GIT_AUTHOR_EMAIL", "tester@example.com")
            .env("GIT_COMMITTER_NAME", "Tester")
            .env("GIT_COMMITTER_EMAIL", "tester@example.com")
            .args(args)
            .output()
            .expect("git should run");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };

    run_git(&["init", "-q", "-b", "main"]);
    std::fs::write(root.join("a.txt"), "1\n").unwrap();
    run_git(&["add", "a.txt"]);
    run_git(&["commit", "-q", "-m", "base commit"]);
    let base = run_git(&["rev-parse", "HEAD"]);

    run_git(&["checkout", "-q", "-b", "side", &base]);
    std::fs::write(root.join("s.txt"), "s\n").unwrap();
    run_git(&["add", "s.txt"]);
    run_git(&["commit", "-q", "-m", "side only commit"]);
    let side_hash = run_git(&["rev-parse", "HEAD"]);

    run_git(&["checkout", "-q", "main"]);
    std::fs::write(root.join("m.txt"), "m\n").unwrap();
    run_git(&["add", "m.txt"]);
    run_git(&["commit", "-q", "-m", "main head commit"]);
    let main_hash = run_git(&["rev-parse", "HEAD"]);

    let ctx = egui::Context::default();
    crate::fonts::FontState::default().install(&ctx);
    let palette = Palette::dark();
    let mut tab = GitLogTab::new(&ctx, 501, root.to_path_buf(), None);
    let mut preview_h = 200.0;

    let wait_loaded = |tab: &mut GitLogTab| {
        let deadline = Instant::now() + Duration::from_secs(15);
        while tab.load_handle.is_some() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
            tab.poll_background(&ctx);
        }
        assert!(tab.load_handle.is_none(), "git log load timed out");
    };
    let pump = |tab: &mut GitLogTab, preview_h: &mut f32, input: egui::RawInput| {
        ctx.run(input, |ctx| {
            CentralPanel::default().show(ctx, |ui| {
                let _ = tab.show(ui, &palette, 13.0, 0, preview_h, true);
            });
        })
    };

    wait_loaded(&mut tab);
    assert_eq!(tab.mode, GitLogMode::Standard);
    assert_eq!(tab.commit_count, 2, "standard mode shows HEAD commits only");
    assert!(
        !tab.rows
            .iter()
            .any(|r| matches!(r, GitLogRow::Commit(c) if c.full_hash == side_hash)),
        "standard mode should not include unrelated local branch"
    );

    // Press Ctrl+G to switch to Graph mode.
    let mut ctrl_g = egui::RawInput::default();
    ctrl_g.events.push(egui::Event::Key {
        key: Key::G,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::COMMAND,
    });
    let _ = pump(&mut tab, &mut preview_h, ctrl_g);
    assert_eq!(tab.mode, GitLogMode::Graph);
    wait_loaded(&mut tab);

    assert_eq!(
        tab.commit_count, 3,
        "graph mode counts commits (excluding connector lines) across all local branches"
    );
    let side_idx = tab
        .rows
        .iter()
        .position(|r| matches!(r, GitLogRow::Commit(c) if c.full_hash == side_hash))
        .expect("graph mode must include commit from side local branch");
    let main_idx = tab
        .rows
        .iter()
        .position(|r| matches!(r, GitLogRow::Commit(c) if c.full_hash == main_hash))
        .expect("graph mode must include HEAD commit");

    // Selecting the side-branch commit disables Inject/Amend with NotOnHead tooltip.
    tab.set_selected_row(Some(side_idx));
    let side_state = tab.commit_edit_action_state(tab.selected_commit());
    assert!(!side_state.can_inject);
    assert!(!side_state.can_amend);
    assert!(side_state
        .amend_disabled_tip
        .is_some_and(|t| t.contains("HEAD")));

    // Selecting the HEAD commit keeps Inject/Amend enabled.
    tab.set_selected_row(Some(main_idx));
    let main_state = tab.commit_edit_action_state(tab.selected_commit());
    assert!(main_state.can_inject);
    assert!(main_state.can_amend);

    // Clicking the toolbar "Graph (Ctrl+G)" checkbox toggles back to Standard mode.
    let out = pump(&mut tab, &mut preview_h, egui::RawInput::default());
    let checkbox_pos = crate::status_ui::collect_rendered_text_rects(&out.shapes)
        .into_iter()
        .find(|(t, _)| t == "Graph (Ctrl+G)")
        .map(|(_, r)| r.center())
        .expect("Graph (Ctrl+G) checkbox should be rendered in toolbar");
    for pressed in [true, false] {
        let mut click = egui::RawInput::default();
        click.events.push(egui::Event::PointerMoved(checkbox_pos));
        click.events.push(egui::Event::PointerButton {
            pos: checkbox_pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        });
        let _ = pump(&mut tab, &mut preview_h, click);
    }
    assert_eq!(tab.mode, GitLogMode::Standard);
    wait_loaded(&mut tab);
    assert_eq!(tab.commit_count, 2);

    // Mode is per-tab and not persisted: a newly constructed tab starts in Standard mode.
    let fresh_tab = GitLogTab::new(&ctx, 502, root.to_path_buf(), None);
    assert_eq!(fresh_tab.mode, GitLogMode::Standard);
}

#[test]
fn graph_connector_clicks_are_ignored_and_ctrl_g_is_blocked_during_modals() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = egui::Context::default();
    crate::fonts::FontState::default().install(&ctx);
    let palette = Palette::dark();

    let (tx, rx) = std::sync::mpsc::channel();
    let mut tab = GitLogTab::new_with_stream(
        503,
        dir.path().to_path_buf(),
        None,
        GitLogStreamHandle::from_receiver(rx),
    );
    tab.mode = GitLogMode::Graph;
    let c0 = GitLogCommit {
        full_hash: "1111111111111111111111111111111111111111".into(),
        short_hash: "1111111".into(),
        subject: "top commit".into(),
        graph_display: Some(Box::new(crate::git_log::GitLogGraphDisplay {
            graph_prefix: "*   ".into(),
            styled_decorations: String::new(),
        })),
        ..sample_commit()
    };
    let c1 = GitLogCommit {
        full_hash: "2222222222222222222222222222222222222222".into(),
        short_hash: "2222222".into(),
        subject: "child commit".into(),
        graph_display: Some(Box::new(crate::git_log::GitLogGraphDisplay {
            graph_prefix: "| * ".into(),
            styled_decorations: String::new(),
        })),
        ..sample_commit()
    };
    tx.send(GitLogEvent::GraphBatch(vec![
        crate::git_log::GitLogGraphLine::Commit(c0),
        crate::git_log::GitLogGraphLine::Connector("|\\  ".into()),
        crate::git_log::GitLogGraphLine::Commit(c1),
    ]))
    .unwrap();
    tx.send(GitLogEvent::Done { elapsed_ms: 1.0 }).unwrap();

    let mut preview_h = 200.0;
    let pump = |tab: &mut GitLogTab, preview_h: &mut f32, input: egui::RawInput| {
        ctx.run(input, |ctx| {
            CentralPanel::default().show(ctx, |ui| {
                let _ = tab.show(ui, &palette, 13.0, 0, preview_h, true);
            });
        })
    };

    let out = pump(&mut tab, &mut preview_h, egui::RawInput::default());
    assert_eq!(tab.selected_row, Some(0));

    // Left- and right-clicking the connector row leaves selection on row 0 and opens no menu.
    let conn_pos = crate::status_ui::collect_rendered_text_rects(&out.shapes)
        .into_iter()
        .find(|(t, _)| t == "|\\  ")
        .map(|(_, r)| r.center())
        .expect("connector row should be rendered");
    for button in [egui::PointerButton::Primary, egui::PointerButton::Secondary] {
        for pressed in [true, false] {
            let mut click = egui::RawInput::default();
            click.events.push(egui::Event::PointerMoved(conn_pos));
            click.events.push(egui::Event::PointerButton {
                pos: conn_pos,
                button,
                pressed,
                modifiers: Modifiers::NONE,
            });
            let _ = pump(&mut tab, &mut preview_h, click);
        }
        assert_eq!(tab.selected_row, Some(0));
        assert!(!tab.is_context_menu_open());
    }

    // Ctrl+G is ignored when the Ui is disabled.
    let mut ctrl_g_disabled = egui::RawInput::default();
    ctrl_g_disabled.events.push(egui::Event::Key {
        key: Key::G,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::COMMAND,
    });
    let _ = ctx.run(ctrl_g_disabled, |ctx| {
        CentralPanel::default().show(ctx, |ui| {
            ui.disable();
            let _ = tab.show(ui, &palette, 13.0, 0, &mut preview_h, true);
        });
    });
    assert_eq!(
        tab.mode,
        GitLogMode::Graph,
        "Ctrl+G must not toggle mode when Ui is disabled"
    );

    // `toggle_mode` explicitly queues `pending_scroll_to = Some(0.0)` so ScrollArea resets.
    tab.scroll_y = 240.0;
    tab.toggle_mode(&ctx);
    assert_eq!(tab.mode, GitLogMode::Standard);
    assert_eq!(tab.pending_scroll_to, Some(0.0));
    tab.mode = GitLogMode::Graph;
    tab.load_handle = None;

    // Ctrl+G is ignored while a modal (e.g. Amend) is open.
    tab.open_test_amend_modal(false);
    let mut ctrl_g = egui::RawInput::default();
    ctrl_g.events.push(egui::Event::Key {
        key: Key::G,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::COMMAND,
    });
    let _ = pump(&mut tab, &mut preview_h, ctrl_g);
    assert_eq!(
        tab.mode,
        GitLogMode::Graph,
        "Ctrl+G must not toggle mode while a modal is open"
    );
}

fn run_git(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .env("LC_ALL", "C")
        .env("GIT_AUTHOR_NAME", "Test User")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test User")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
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

#[test]
fn local_branches_checkbox_order_shortcut_and_graph_disable_behavior() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    run_git(root, &["init", "-q", "-b", "main"]);
    std::fs::write(root.join("base.txt"), "base\n").unwrap();
    run_git(root, &["add", "."]);
    run_git(root, &["commit", "-q", "-m", "base"]);
    let base_hash = run_git(root, &["rev-parse", "HEAD"]);
    run_git(root, &["update-ref", "refs/remotes/origin/main", &base_hash]);

    std::fs::write(root.join("main.txt"), "m1\n").unwrap();
    run_git(root, &["add", "."]);
    run_git(root, &["commit", "-q", "-m", "main local"]);
    let main_hash = run_git(root, &["rev-parse", "HEAD"]);

    run_git(root, &["checkout", "-q", "-b", "topic", &base_hash]);
    std::fs::write(root.join("topic.txt"), "t1\n").unwrap();
    run_git(root, &["add", "."]);
    run_git(root, &["commit", "-q", "-m", "topic local"]);
    let topic_hash = run_git(root, &["rev-parse", "HEAD"]);
    run_git(root, &["checkout", "-q", "main"]);

    let ctx = egui::Context::default();
    crate::fonts::FontState::default().install(&ctx);
    let palette = Palette::dark();
    let mut tab = GitLogTab::new(&ctx, 601, root.to_path_buf(), None);
    let mut preview_h = 200.0;
    let wait_loaded = |tab: &mut GitLogTab| {
        let deadline = Instant::now() + Duration::from_secs(15);
        while tab.load_handle.is_some() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
            tab.poll_background(&ctx);
        }
        assert!(tab.load_handle.is_none(), "git log load timed out");
    };
    let pump = |tab: &mut GitLogTab, preview_h: &mut f32, input: egui::RawInput| {
        ctx.run(input, |ctx| {
            CentralPanel::default().show(ctx, |ui| {
                let _ = tab.show(ui, &palette, 13.0, 0, preview_h, true);
            });
        })
    };
    let click_at = |tab: &mut GitLogTab, preview_h: &mut f32, pos: egui::Pos2| {
        for pressed in [true, false] {
            let mut ev = egui::RawInput::default();
            ev.events.push(egui::Event::PointerMoved(pos));
            ev.events.push(egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: Modifiers::NONE,
            });
            let _ = pump(tab, preview_h, ev);
        }
    };
    let cmd_key = |key: Key| {
        let mut ev = egui::RawInput::default();
        ev.events.push(egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::COMMAND,
        });
        ev
    };

    wait_loaded(&mut tab);
    let out = pump(&mut tab, &mut preview_h, egui::RawInput::default());
    let rects = crate::status_ui::collect_rendered_text_rects(&out.shapes);
    let local_rect = rects
        .iter()
        .find(|(t, _)| t == "Show local branches (Ctrl+B)")
        .map(|(_, r)| *r)
        .expect("Show local branches (Ctrl+B) checkbox should render");
    let graph_rect = rects
        .iter()
        .find(|(t, _)| t == "Graph (Ctrl+G)")
        .map(|(_, r)| *r)
        .expect("Graph (Ctrl+G) checkbox should render");
    assert!(
        local_rect.min.x < graph_rect.min.x,
        "local branches checkbox must appear before Graph checkbox"
    );

    // Ctrl+B switches to LocalBranches mode and groups HEAD + topic with a separator.
    let _ = pump(&mut tab, &mut preview_h, cmd_key(Key::B));
    assert_eq!(tab.mode, GitLogMode::LocalBranches);
    assert!(tab.show_local_branches);
    wait_loaded(&mut tab);
    assert_eq!(tab.commit_count, 4);
    assert!(matches!(tab.rows[2], GitLogRow::Separator { .. }));
    assert!(matches!(&tab.rows[0], GitLogRow::Commit(c) if c.full_hash == main_hash));
    assert!(matches!(&tab.rows[3], GitLogRow::Commit(c) if c.full_hash == topic_hash));

    // Enabling Graph mode grays out the local-branches checkbox while preserving its checked state.
    let _ = pump(&mut tab, &mut preview_h, cmd_key(Key::G));
    assert_eq!(tab.mode, GitLogMode::Graph);
    assert!(tab.show_local_branches);
    wait_loaded(&mut tab);

    let out_graph = pump(&mut tab, &mut preview_h, egui::RawInput::default());
    let disabled_local_pos = crate::status_ui::collect_rendered_text_rects(&out_graph.shapes)
        .into_iter()
        .find(|(t, _)| t == "Show local branches (Ctrl+B)")
        .map(|(_, r)| r.center())
        .unwrap();
    click_at(&mut tab, &mut preview_h, disabled_local_pos);
    let _ = pump(&mut tab, &mut preview_h, cmd_key(Key::B));
    assert_eq!(tab.mode, GitLogMode::Graph);
    assert!(
        tab.show_local_branches,
        "clicking or pressing Ctrl+B while Graph is active must not toggle Show local branches"
    );

    // Disabling Graph restores LocalBranches because the checkbox stayed checked.
    let _ = pump(&mut tab, &mut preview_h, cmd_key(Key::G));
    assert_eq!(tab.mode, GitLogMode::LocalBranches);
    wait_loaded(&mut tab);

    // Ctrl+B is ignored while a modal is open.
    tab.open_test_amend_modal(false);
    let _ = pump(&mut tab, &mut preview_h, cmd_key(Key::B));
    assert_eq!(tab.mode, GitLogMode::LocalBranches);
    tab.amend_modal = None;

    // Clicking the checkbox toggles back to Standard mode.
    click_at(&mut tab, &mut preview_h, local_rect.center());
    assert_eq!(tab.mode, GitLogMode::Standard);
    assert!(!tab.show_local_branches);
}

#[test]
fn local_branches_replace_preserves_selection_and_disambiguates_duplicate_bases() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = egui::Context::default();
    crate::fonts::FontState::default().install(&ctx);
    let palette = Palette::dark();

    let (tx, rx) = std::sync::mpsc::channel();
    let mut tab = GitLogTab::new_with_stream(
        602,
        dir.path().to_path_buf(),
        None,
        GitLogStreamHandle::from_receiver(rx),
    );
    tab.mode = GitLogMode::LocalBranches;
    tab.show_local_branches = true;

    let head = GitLogCommit {
        full_hash: "1111111111111111111111111111111111111111".into(),
        short_hash: "11111111".into(),
        subject: "head local".into(),
        ..sample_commit()
    };
    let base0 = GitLogCommit {
        full_hash: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
        short_hash: "aaaaaaaa".into(),
        subject: "shared base".into(),
        is_upstream_base: true,
        occurrence: 0,
        ..sample_commit()
    };
    let base1 = GitLogCommit {
        occurrence: 1,
        ..base0.clone()
    };
    let other = GitLogCommit {
        full_hash: "2222222222222222222222222222222222222222".into(),
        short_hash: "22222222".into(),
        subject: "other local".into(),
        ..sample_commit()
    };

    tx.send(GitLogEvent::Meta {
        android_repo: None,
        main_dirty: true,
        parent_repo: None,
        submodules: Vec::new(),
    })
    .unwrap();
    tx.send(GitLogEvent::LocalBranchesReplace {
        items: vec![
            crate::git_log::GitLogLocalBranchesItem::Commit(head.clone()),
            crate::git_log::GitLogLocalBranchesItem::Commit(base0.clone()),
        ],
        is_final: false,
    })
    .unwrap();
    tab.poll_background(&ctx);
    assert_eq!(tab.header_count, 1);
    assert_eq!(tab.commit_count, 2);

    // User selects `head` during the fast preview; final replace must keep it selected.
    tab.user_selected = true;
    tab.set_selected_row(Some(1));

    tx.send(GitLogEvent::LocalBranchesReplace {
        items: vec![
            crate::git_log::GitLogLocalBranchesItem::Commit(head.clone()),
            crate::git_log::GitLogLocalBranchesItem::Commit(base0),
            crate::git_log::GitLogLocalBranchesItem::Separator,
            crate::git_log::GitLogLocalBranchesItem::Commit(other),
            crate::git_log::GitLogLocalBranchesItem::Commit(base1),
        ],
        is_final: true,
    })
    .unwrap();
    tab.poll_background(&ctx);
    assert_eq!(tab.selected_row, Some(1));
    assert_eq!(tab.commit_count, 4);

    // Duplicate base rows get distinct stable keys and `[BASE]` tracks the chosen occurrence.
    assert_ne!(tab.rows[2].stable_key(), tab.rows[5].stable_key());
    assert!(!tab.rows[3].is_selectable());
    assert_eq!(
        step_selectable_row(&tab.rows, Some(2), 5, LogListNav::Down),
        Some(4)
    );
    tab.set_selected_row(Some(5));
    tab.toggle_base_on_selected();
    assert_eq!(
        tab.base_row_key.as_deref(),
        Some("commit:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa#1")
    );

    let mut preview_h = 200.0;
    let out = ctx.run(egui::RawInput::default(), |ctx| {
        CentralPanel::default().show(ctx, |ui| {
            let _ = tab.show(ui, &palette, 13.0, 0, &mut preview_h, true);
        });
    });
    let base_badges = crate::status_ui::collect_rendered_text_rects(&out.shapes)
        .into_iter()
        .filter(|(t, _)| t.contains("[BASE]"))
        .count();
    assert_eq!(base_badges, 1, "only the chosen duplicate occurrence should render [BASE]");

    // Switching out of LocalBranches clears occurrence pinning on selected/restore keys and base row,
    // so an immediate refresh before the first batch arrives does not restore `#1`.
    tab.toggle_local_branches(&ctx);
    assert_eq!(tab.mode, GitLogMode::Standard);
    assert_eq!(tab.base_row_key, None);
    assert_eq!(
        tab.selected_key.as_deref(),
        Some("commit:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
    );
    assert_eq!(
        tab.pending_restore_key.as_deref(),
        Some("commit:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
    );
    tab.refresh(&ctx);
    assert_eq!(
        tab.pending_restore_key.as_deref(),
        Some("commit:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
    );

    // Non-commit keys containing `#` (e.g. submodule or parent paths) are never stripped.
    assert_eq!(strip_commit_occurrence_suffix("parent:/tmp/repo#1"), None);
    assert_eq!(strip_commit_occurrence_suffix("dirty_sub:mods/foo#2"), None);
    assert_eq!(
        strip_commit_occurrence_suffix("commit:abcd#3"),
        Some("commit:abcd")
    );

    // On refresh inside LocalBranches, `commit:<hash>#1` falls back to occurrence 0
    // only on the final replacement (not during a `HEAD`-only preview).
    let (tx2, rx2) = std::sync::mpsc::channel();
    let mut tab2 = GitLogTab::new_with_stream(
        603,
        dir.path().to_path_buf(),
        None,
        GitLogStreamHandle::from_receiver(rx2),
    );
    tab2.mode = GitLogMode::LocalBranches;
    tab2.pending_restore_key = Some("commit:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa#1".into());
    let shared_only = GitLogCommit {
        full_hash: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
        short_hash: "aaaaaaaa".into(),
        subject: "shared base".into(),
        is_upstream_base: true,
        occurrence: 0,
        ..sample_commit()
    };
    tx2.send(GitLogEvent::LocalBranchesReplace {
        items: vec![
            crate::git_log::GitLogLocalBranchesItem::Commit(head.clone()),
            crate::git_log::GitLogLocalBranchesItem::Commit(shared_only.clone()),
        ],
        is_final: false,
    })
    .unwrap();
    tab2.poll_background(&ctx);
    assert_eq!(
        tab2.pending_restore_key.as_deref(),
        Some("commit:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa#1"),
        "preview must not consume a pending #1 restore key via fallback"
    );

    tx2.send(GitLogEvent::LocalBranchesReplace {
        items: vec![
            crate::git_log::GitLogLocalBranchesItem::Commit(head),
            crate::git_log::GitLogLocalBranchesItem::Commit(shared_only),
        ],
        is_final: true,
    })
    .unwrap();
    tab2.poll_background(&ctx);
    assert_eq!(tab2.pending_restore_key, None);
    assert_eq!(tab2.selected_row, Some(1));

    // When a user-selected preview row disappears on final replacement, fallback
    // returns to row 0 and queues `pending_scroll_to_selected`.
    tab2.pending_scroll_to_selected = false;
    tx2.send(GitLogEvent::LocalBranchesReplace {
        items: vec![crate::git_log::GitLogLocalBranchesItem::Commit(
            GitLogCommit {
                full_hash: "3333333333333333333333333333333333333333".into(),
                short_hash: "33333333".into(),
                subject: "new head".into(),
                ..sample_commit()
            },
        )],
        is_final: true,
    })
    .unwrap();
    tab2.poll_background(&ctx);
    assert_eq!(tab2.selected_row, Some(0));
    assert!(tab2.pending_scroll_to_selected);
}

#[test]
fn context_menu_copy_branch_name_appears_before_hash_in_local_and_graph_modes() {
    use crate::tree_list::test_support::{
        copied_texts, find_text_center, key_input, pointer_button_input,
    };

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let commit_at = |msg: &str, ts: &str| {
        let out = std::process::Command::new("git")
            .env("LC_ALL", "C")
            .env("GIT_AUTHOR_NAME", "Test User")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test User")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .env("GIT_AUTHOR_DATE", ts)
            .env("GIT_COMMITTER_DATE", ts)
            .current_dir(root)
            .args(["commit", "-q", "-m", msg])
            .output()
            .expect("git commit should spawn");
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    };

    run_git(root, &["init", "-q", "-b", "main"]);
    std::fs::write(root.join("a.txt"), "1\n").unwrap();
    run_git(root, &["add", "."]);
    commit_at("base", "1700000001 +0000");
    let base = run_git(root, &["rev-parse", "HEAD"]);
    run_git(root, &["update-ref", "refs/remotes/origin/main", &base]);

    std::fs::write(root.join("m1.txt"), "m1\n").unwrap();
    run_git(root, &["add", "."]);
    commit_at("main parent", "1700000010 +0000");
    std::fs::write(root.join("m2.txt"), "m2\n").unwrap();
    run_git(root, &["add", "."]);
    commit_at("main tip", "1700000020 +0000");

    run_git(root, &["checkout", "-q", "-b", "feat/alpha", &base]);
    std::fs::write(root.join("f.txt"), "f\n").unwrap();
    run_git(root, &["add", "."]);
    commit_at("feat tip", "1700000030 +0000");
    run_git(root, &["branch", "feat-alias"]);
    run_git(root, &["checkout", "-q", "main"]);

    let ctx = egui::Context::default();
    crate::fonts::FontState::default().install(&ctx);
    let palette = Palette::dark();
    let mut tab = GitLogTab::new(&ctx, 610, root.to_path_buf(), None);
    let mut preview_h = 200.0;
    let wait_loaded = |tab: &mut GitLogTab| {
        let deadline = Instant::now() + Duration::from_secs(15);
        while tab.load_handle.is_some() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
            tab.poll_background(&ctx);
        }
        assert!(tab.load_handle.is_none(), "git log load timed out");
    };
    let pump = |tab: &mut GitLogTab, preview_h: &mut f32, input: egui::RawInput| {
        ctx.run(input, |ctx| {
            CentralPanel::default().show(ctx, |ui| {
                let _ = tab.show(ui, &palette, 13.0, 0, preview_h, true);
            });
        })
    };
    let click = |tab: &mut GitLogTab,
                 preview_h: &mut f32,
                 pos: egui::Pos2,
                 button: egui::PointerButton| {
        let _ = pump(tab, preview_h, pointer_button_input(pos, button, true));
        pump(tab, preview_h, pointer_button_input(pos, button, false))
    };
    let find_rect = |out: &egui::FullOutput, needle: &str| {
        crate::status_ui::collect_rendered_text_rects(&out.shapes)
            .into_iter()
            .find(|(t, _)| t == needle)
            .map(|(_, r)| r)
    };
    let open_menu_on_row = |tab: &mut GitLogTab, preview_h: &mut f32, subject: &str| {
        let idx = tab
            .rows
            .iter()
            .position(|r| matches!(r, GitLogRow::Commit(c) if c.subject == subject))
            .unwrap_or_else(|| panic!("row with subject {subject:?} not found"));
        tab.set_selected_row(Some(idx));
        let _ = pump(tab, preview_h, egui::RawInput::default());
        let _ = pump(tab, preview_h, key_input(Key::F10, Modifiers::NONE));
        let menu_frame = pump(tab, preview_h, egui::RawInput::default());
        assert!(
            tab.is_context_menu_open(),
            "context menu did not open for {subject:?} in {:?}",
            tab.mode
        );
        menu_frame
    };

    wait_loaded(&mut tab);
    for expected_mode in [
        GitLogMode::Standard,
        GitLogMode::LocalBranches,
        GitLogMode::Graph,
    ] {
        match expected_mode {
            GitLogMode::Standard => {}
            GitLogMode::LocalBranches => tab.toggle_local_branches(&ctx),
            GitLogMode::Graph => tab.toggle_mode(&ctx),
        }
        wait_loaded(&mut tab);

        // Single local branch on `main tip`: "Copy Branch Name" sits above "Copy Commit Hash".
        let menu_frame = open_menu_on_row(&mut tab, &mut preview_h, "main tip");
        let copy_branch = find_rect(&menu_frame, "Copy Branch Name")
            .expect("Copy Branch Name should render");
        let copy_hash = find_rect(&menu_frame, "Copy Commit Hash")
            .expect("Copy Commit Hash should render");
        assert!(
            copy_branch.min.y < copy_hash.min.y,
            "Copy Branch Name must appear before Copy Commit Hash in {expected_mode:?}"
        );
        let click_out = click(
            &mut tab,
            &mut preview_h,
            copy_branch.center(),
            egui::PointerButton::Primary,
        );
        assert_eq!(copied_texts(&click_out), vec!["main"]);
        assert_eq!(tab.status_message.as_deref(), Some("Copied branch name: main"));

        // Remote-only fallback on `base` (`origin/main`).
        let menu_frame = open_menu_on_row(&mut tab, &mut preview_h, "base");
        let copy_remote = find_text_center(&menu_frame.shapes, &|t| t == "Copy Branch Name")
            .expect("Copy Branch Name should render on remote-only base");
        let click_out = click(
            &mut tab,
            &mut preview_h,
            copy_remote,
            egui::PointerButton::Primary,
        );
        assert_eq!(copied_texts(&click_out), vec!["origin/main"]);

        // Commit with no branch ref renders "Copy Branch Name" disabled.
        let menu_frame = open_menu_on_row(&mut tab, &mut preview_h, "main parent");
        let disabled_pos = find_text_center(&menu_frame.shapes, &|t| t == "Copy Branch Name")
            .expect("disabled Copy Branch Name should still render");
        let click_out = click(
            &mut tab,
            &mut preview_h,
            disabled_pos,
            egui::PointerButton::Primary,
        );
        assert!(copied_texts(&click_out).is_empty());
        let _ = pump(&mut tab, &mut preview_h, key_input(Key::Escape, Modifiers::NONE));

        // Multiple local branches on `feat tip` (including one with `/`): each gets its own item.
        if expected_mode != GitLogMode::Standard {
            let menu_frame = open_menu_on_row(&mut tab, &mut preview_h, "feat tip");
            assert!(
                find_rect(&menu_frame, "Copy Branch Name (feat-alias)").is_some(),
                "feat-alias copy item should render"
            );
            let alpha_pos =
                find_text_center(&menu_frame.shapes, &|t| t == "Copy Branch Name (feat/alpha)")
                    .expect("feat/alpha copy item should render");
            let click_out = click(
                &mut tab,
                &mut preview_h,
                alpha_pos,
                egui::PointerButton::Primary,
            );
            assert_eq!(copied_texts(&click_out), vec!["feat/alpha"]);
        }
    }

    // Over 8 local branches on one commit caps menu entries at 8 with an overflow label.
    for i in 1..=8 {
        run_git(root, &["branch", &format!("feat-extra-{i}"), "feat/alpha"]);
    }
    tab.refresh(&ctx);
    wait_loaded(&mut tab);
    let menu_frame = open_menu_on_row(&mut tab, &mut preview_h, "feat tip");
    let branch_items = crate::status_ui::collect_rendered_text_rects(&menu_frame.shapes)
        .into_iter()
        .filter(|(t, _)| t.starts_with("Copy Branch Name ("))
        .count();
    assert_eq!(branch_items, 8);
    assert!(
        find_rect(&menu_frame, "… (2 more)").is_some(),
        "overflow indicator should appear when > 8 branches point to one commit"
    );
}

#[test]
fn android_repo_row_renders_first_skips_initial_selection_and_emits_open_repo_action() {
    let dir = tempfile::tempdir().unwrap();
    let repo_top = PathBuf::from("/workspace/androidx");
    let ctx = egui::Context::default();
    crate::fonts::FontState::default().install(&ctx);
    let palette = Palette::dark();

    // 1. Clean repo where Meta arrives BEFORE CommitsBatch:
    // provisional selection falls back to row 0 (AndroidRepo), then advances to row 1 (commit)
    // once commits arrive because the user hasn't explicitly interacted.
    let (tx, rx) = std::sync::mpsc::channel();
    let mut tab = GitLogTab::new_with_stream(
        401,
        dir.path().to_path_buf(),
        None,
        GitLogStreamHandle::from_receiver(rx),
    );
    tx.send(GitLogEvent::Meta {
        android_repo: Some(repo_top.clone()),
        main_dirty: false,
        parent_repo: None,
        submodules: Vec::new(),
    })
    .unwrap();
    tab.poll_background(&ctx);
    assert_eq!(tab.rows, vec![GitLogRow::AndroidRepo(repo_top.clone())]);
    assert_eq!(tab.selected_row, Some(0));
    assert!(!tab.user_selected);

    tx.send(GitLogEvent::CommitsBatch(vec![sample_commit()])).unwrap();
    tab.poll_background(&ctx);
    assert_eq!(tab.selected_row, Some(1));
    assert!(matches!(tab.rows[0], GitLogRow::AndroidRepo(_)));
    assert!(matches!(tab.rows[1], GitLogRow::Commit(_)));

    // 2. Dirty repo where CommitsBatch arrives BEFORE Meta:
    // [Open repo] is inserted at row 0 and initial selection lands on row 1 ([Local changes]).
    let (tx2, rx2) = std::sync::mpsc::channel();
    let mut tab2 = GitLogTab::new_with_stream(
        402,
        dir.path().to_path_buf(),
        None,
        GitLogStreamHandle::from_receiver(rx2),
    );
    tx2.send(GitLogEvent::CommitsBatch(vec![sample_commit()])).unwrap();
    tab2.poll_background(&ctx);
    assert_eq!(tab2.selected_row, Some(0));
    tx2.send(GitLogEvent::Meta {
        android_repo: Some(repo_top.clone()),
        main_dirty: true,
        parent_repo: None,
        submodules: Vec::new(),
    })
    .unwrap();
    tab2.poll_background(&ctx);
    assert_eq!(tab2.selected_row, Some(1));
    assert!(matches!(tab2.rows[0], GitLogRow::AndroidRepo(_)));
    assert!(matches!(tab2.rows[1], GitLogRow::LocalChanges));

    // 3. Explicit user selection of [Open repo] before CommitsBatch arrives is preserved.
    let (tx3, rx3) = std::sync::mpsc::channel();
    let mut tab3 = GitLogTab::new_with_stream(
        403,
        dir.path().to_path_buf(),
        None,
        GitLogStreamHandle::from_receiver(rx3),
    );
    tx3.send(GitLogEvent::Meta {
        android_repo: Some(repo_top.clone()),
        main_dirty: false,
        parent_repo: None,
        submodules: Vec::new(),
    })
    .unwrap();
    tab3.poll_background(&ctx);
    tab3.user_selected = true;
    tx3.send(GitLogEvent::CommitsBatch(vec![sample_commit()])).unwrap();
    tab3.poll_background(&ctx);
    assert_eq!(tab3.selected_row, Some(0));
    assert!(matches!(tab3.rows[0], GitLogRow::AndroidRepo(_)));

    // 4. LocalBranchesReplace after Meta (clean repo) advances off provisional AndroidRepo.
    let (tx4, rx4) = std::sync::mpsc::channel();
    let mut tab4 = GitLogTab::new_with_stream(
        404,
        dir.path().to_path_buf(),
        None,
        GitLogStreamHandle::from_receiver(rx4),
    );
    tab4.mode = GitLogMode::LocalBranches;
    tx4.send(GitLogEvent::Meta {
        android_repo: Some(repo_top.clone()),
        main_dirty: false,
        parent_repo: None,
        submodules: Vec::new(),
    })
    .unwrap();
    tab4.poll_background(&ctx);
    assert_eq!(tab4.selected_row, Some(0));
    tx4.send(GitLogEvent::LocalBranchesReplace {
        items: vec![crate::git_log::GitLogLocalBranchesItem::Commit(sample_commit())],
        is_final: true,
    })
    .unwrap();
    tab4.poll_background(&ctx);
    assert_eq!(tab4.selected_row, Some(1));
    assert!(matches!(tab4.rows[1], GitLogRow::Commit(_)));

    // 5. Render text format (`[Open repo]  <path>`), Space rejects base, Up + Enter emits OpenRepoTop.
    let mut preview_h = 200.0;
    let pump = |tab: &mut GitLogTab, preview_h: &mut f32, events: Vec<egui::Event>| {
        let mut action = None;
        let out = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(900.0, 600.0),
                )),
                events,
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    if let Some(a) = tab.show(ui, &palette, 13.0, 0, preview_h, true) {
                        action = Some(a);
                    }
                });
            },
        );
        (out, action)
    };

    let (first_frame, first_action) = pump(&mut tab, &mut preview_h, Vec::new());
    assert!(first_action.is_none());
    // Second frame lets `list_focus_id` gain focus and install its arrow-key lock filter.
    let (_, settle_action) = pump(&mut tab, &mut preview_h, Vec::new());
    assert!(settle_action.is_none());
    let expected_row_text = format!("[Open repo]  {}", repo_top.display());
    let rendered_texts: Vec<String> =
        crate::status_ui::collect_rendered_text_rects(&first_frame.shapes)
            .into_iter()
            .map(|(t, _)| t)
            .collect();
    assert!(
        rendered_texts.iter().any(|t| t == &expected_row_text),
        "expected {expected_row_text:?} in rendered rows, got {rendered_texts:?}"
    );
    assert_eq!(tab.selected_row, Some(1));

    // Press ArrowUp to move selection to row 0 ([Open repo]).
    let (_, nav_action) = pump(
        &mut tab,
        &mut preview_h,
        vec![egui::Event::Key {
            key: Key::ArrowUp,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        }],
    );
    assert!(nav_action.is_none());
    assert_eq!(tab.selected_row, Some(0));

    // Pressing Space via keyboard on [Open repo] must not set a base target.
    let (_, space_action) = pump(
        &mut tab,
        &mut preview_h,
        vec![egui::Event::Key {
            key: Key::Space,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        }],
    );
    assert!(space_action.is_none());
    assert!(tab.base_target.is_none());

    // Pressing F10 on [Open repo] must not open a commit context menu.
    let (_, f10_action) = pump(
        &mut tab,
        &mut preview_h,
        vec![egui::Event::Key {
            key: Key::F10,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        }],
    );
    assert!(f10_action.is_none());
    assert!(!tab.is_context_menu_open());

    // Pressing Enter on [Open repo] emits GitLogAction::OpenRepoTop(repo_top).
    let (enter_frame, enter_action) = pump(
        &mut tab,
        &mut preview_h,
        vec![egui::Event::Key {
            key: Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        }],
    );
    assert!(
        matches!(enter_action, Some(GitLogAction::OpenRepoTop(ref p)) if p == &repo_top),
        "expected OpenRepoTop({repo_top:?}), got something else"
    );

    // Double-clicking the rendered `[Open repo]  <path>` row also emits OpenRepoTop.
    let row_center = crate::status_ui::collect_rendered_text_rects(&enter_frame.shapes)
        .into_iter()
        .find(|(t, _)| t == &expected_row_text)
        .map(|(_, rect)| rect.center())
        .expect("expected rendered [Open repo] row rect");
    let click_events = || {
        vec![
            egui::Event::PointerMoved(row_center),
            egui::Event::PointerButton {
                pos: row_center,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: Modifiers::NONE,
            },
            egui::Event::PointerButton {
                pos: row_center,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: Modifiers::NONE,
            },
        ]
    };
    let mut dbl_action = None;
    for t in [1.0, 1.05] {
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(900.0, 600.0),
                )),
                time: Some(t),
                events: click_events(),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    if let Some(a) = tab.show(ui, &palette, 13.0, 0, &mut preview_h, true) {
                        dbl_action = Some(a);
                    }
                });
            },
        );
    }
    assert!(
        matches!(dbl_action, Some(GitLogAction::OpenRepoTop(ref p)) if p == &repo_top),
        "expected double-click on [Open repo] to emit OpenRepoTop"
    );

    // 6. Refresh preserves explicit selection on [Open repo].
    let (tx5, rx5) = std::sync::mpsc::channel();
    let mut tab5 = GitLogTab::new_with_stream(
        405,
        dir.path().to_path_buf(),
        None,
        GitLogStreamHandle::from_receiver(rx5),
    );
    tab5.pending_restore_key = Some(GitLogRow::AndroidRepo(repo_top.clone()).stable_key());
    tx5.send(GitLogEvent::Meta {
        android_repo: Some(repo_top.clone()),
        main_dirty: true,
        parent_repo: None,
        submodules: Vec::new(),
    })
    .unwrap();
    tx5.send(GitLogEvent::CommitsBatch(vec![sample_commit()])).unwrap();
    tab5.poll_background(&ctx);
    assert_eq!(tab5.selected_row, Some(0));
    assert!(tab5.user_selected);

    // 7. Provisional [Open repo] fallback must NOT be promoted to user_selected across
    // refresh / mode round-trips (e.g. Ctrl+B on a clean synced project with 0 local commits).
    let (tx6, rx6) = std::sync::mpsc::channel();
    let mut tab6 = GitLogTab::new_with_stream(
        406,
        dir.path().to_path_buf(),
        None,
        GitLogStreamHandle::from_receiver(rx6),
    );
    tab6.mode = GitLogMode::LocalBranches;
    tx6.send(GitLogEvent::Meta {
        android_repo: Some(repo_top.clone()),
        main_dirty: false,
        parent_repo: None,
        submodules: Vec::new(),
    })
    .unwrap();
    tx6.send(GitLogEvent::LocalBranchesReplace {
        items: Vec::new(),
        is_final: true,
    })
    .unwrap();
    tx6.send(GitLogEvent::Done { elapsed_ms: 1.0 }).unwrap();
    tab6.poll_background(&ctx);
    assert_eq!(tab6.selected_row, Some(0));
    assert!(!tab6.user_selected);

    // Switching back to Standard mode (and even a follow-up refresh before rows arrive)
    // must NOT lock onto [Open repo] via stale `selected_key`.
    tab6.switch_mode(&ctx, GitLogMode::Standard);
    assert_eq!(tab6.pending_restore_key, None);
    assert_eq!(tab6.selected_key, None);
    tab6.refresh(&ctx);
    assert_eq!(tab6.pending_restore_key, None);
    assert_eq!(tab6.selected_key, None);
    let (tx6b, rx6b) = std::sync::mpsc::channel();
    tab6.load_handle = Some(GitLogStreamHandle::from_receiver(rx6b));
    tx6b.send(GitLogEvent::Meta {
        android_repo: Some(repo_top.clone()),
        main_dirty: false,
        parent_repo: None,
        submodules: Vec::new(),
    })
    .unwrap();
    tx6b.send(GitLogEvent::CommitsBatch(vec![sample_commit()])).unwrap();
    tab6.poll_background(&ctx);
    assert_eq!(tab6.selected_row, Some(1));
    assert!(matches!(tab6.rows[1], GitLogRow::Commit(_)));
    assert!(!tab6.user_selected);

    // Unresolved `commit:<hash>#1` restore key in LocalBranches with provisional [Open repo]
    // survives switch_mode(Standard) + immediate refresh() with `#1` stripped.
    let (tx6c, rx6c) = std::sync::mpsc::channel();
    let mut tab6c = GitLogTab::new_with_stream(
        410,
        dir.path().to_path_buf(),
        None,
        GitLogStreamHandle::from_receiver(rx6c),
    );
    let base_commit = sample_commit();
    tab6c.mode = GitLogMode::LocalBranches;
    tab6c.pending_restore_key = Some(format!("commit:{}#1", base_commit.full_hash));
    tx6c.send(GitLogEvent::Meta {
        android_repo: Some(repo_top.clone()),
        main_dirty: false,
        parent_repo: None,
        submodules: Vec::new(),
    })
    .unwrap();
    tab6c.poll_background(&ctx);
    assert_eq!(tab6c.selected_row, Some(0));
    assert!(!tab6c.user_selected);
    tab6c.switch_mode(&ctx, GitLogMode::Standard);
    let expected_commit_key = format!("commit:{}", base_commit.full_hash);
    assert_eq!(tab6c.pending_restore_key.as_deref(), Some(expected_commit_key.as_str()));
    assert_eq!(tab6c.selected_key.as_deref(), Some(expected_commit_key.as_str()));
    tab6c.refresh(&ctx);
    assert_eq!(tab6c.pending_restore_key.as_deref(), Some(expected_commit_key.as_str()));

    // 8. GraphBatch arriving after Meta advances past both [Open repo] and GraphConnector.
    let (tx7, rx7) = std::sync::mpsc::channel();
    let mut tab7 = GitLogTab::new_with_stream(
        407,
        dir.path().to_path_buf(),
        None,
        GitLogStreamHandle::from_receiver(rx7),
    );
    tab7.mode = GitLogMode::Graph;
    tx7.send(GitLogEvent::Meta {
        android_repo: Some(repo_top.clone()),
        main_dirty: false,
        parent_repo: None,
        submodules: Vec::new(),
    })
    .unwrap();
    tab7.poll_background(&ctx);
    assert_eq!(tab7.selected_row, Some(0));
    tx7.send(GitLogEvent::GraphBatch(vec![
        crate::git_log::GitLogGraphLine::Connector("|\\".into()),
        crate::git_log::GitLogGraphLine::Commit(sample_commit()),
    ]))
    .unwrap();
    tab7.poll_background(&ctx);
    assert_eq!(tab7.selected_row, Some(2));
    assert!(matches!(tab7.rows[2], GitLogRow::Commit(_)));

    // 9. Empty/unborn clean repo keeps [Open repo] selected as fallback and activates on Enter;
    // when [Parent] is also present, default selection skips [Open repo] and lands on [Parent].
    let (tx8, rx8) = std::sync::mpsc::channel();
    let mut tab8 = GitLogTab::new_with_stream(
        408,
        dir.path().to_path_buf(),
        None,
        GitLogStreamHandle::from_receiver(rx8),
    );
    tx8.send(GitLogEvent::Meta {
        android_repo: Some(repo_top.clone()),
        main_dirty: false,
        parent_repo: None,
        submodules: Vec::new(),
    })
    .unwrap();
    tx8.send(GitLogEvent::Done { elapsed_ms: 1.0 }).unwrap();
    tab8.poll_background(&ctx);
    assert_eq!(tab8.selected_row, Some(0));
    assert!(matches!(
        tab8.activate_row(&ctx, 0),
        Some(GitLogAction::OpenRepoTop(ref p)) if p == &repo_top
    ));

    let (tx9, rx9) = std::sync::mpsc::channel();
    let mut tab9 = GitLogTab::new_with_stream(
        409,
        dir.path().to_path_buf(),
        None,
        GitLogStreamHandle::from_receiver(rx9),
    );
    tx9.send(GitLogEvent::Meta {
        android_repo: Some(repo_top.clone()),
        main_dirty: false,
        parent_repo: Some(PathBuf::from("/workspace/androidx/parent")),
        submodules: Vec::new(),
    })
    .unwrap();
    tab9.poll_background(&ctx);
    assert_eq!(tab9.selected_row, Some(1));
    assert!(matches!(tab9.rows[1], GitLogRow::ParentRepo(_)));

    // 10. Three-step streaming order (early Meta -> CommitsBatch -> dirty follow-up Meta):
    // provisional [Open repo] skips preview load while streaming so the arriving commit
    // preview starts immediately with no 75ms debounce, and follow-up dirty Meta moves
    // initial selection to [Local changes].
    let (tx10, rx10) = std::sync::mpsc::channel();
    let mut tab10 = GitLogTab::new_with_stream(
        411,
        dir.path().to_path_buf(),
        None,
        GitLogStreamHandle::from_receiver(rx10),
    );
    tx10.send(GitLogEvent::Meta {
        android_repo: Some(repo_top.clone()),
        main_dirty: false,
        parent_repo: None,
        submodules: Vec::new(),
    })
    .unwrap();
    tab10.poll_background(&ctx);
    tab10.ensure_preview_for_selection(&ctx);
    assert_eq!(tab10.selected_row, Some(0));
    assert_eq!(tab10.preview_loaded_key, None);
    assert!(tab10.preview_debounce.is_none());

    let c10 = sample_commit();
    let c10_key = GitLogRow::Commit(Box::new(c10.clone())).stable_key();
    tx10.send(GitLogEvent::CommitsBatch(vec![c10])).unwrap();
    tab10.poll_background(&ctx);
    tab10.ensure_preview_for_selection(&ctx);
    assert_eq!(tab10.selected_row, Some(1));
    assert_eq!(tab10.preview_loaded_key.as_deref(), Some(c10_key.as_str()));
    assert!(tab10.preview_debounce.is_none());

    tx10.send(GitLogEvent::Meta {
        android_repo: Some(repo_top.clone()),
        main_dirty: true,
        parent_repo: None,
        submodules: Vec::new(),
    })
    .unwrap();
    tx10.send(GitLogEvent::Done { elapsed_ms: 1.0 }).unwrap();
    tab10.poll_background(&ctx);
    assert_eq!(tab10.selected_row, Some(1));
    assert!(matches!(tab10.rows[0], GitLogRow::AndroidRepo(_)));
    assert!(matches!(tab10.rows[1], GitLogRow::LocalChanges));
    assert!(matches!(tab10.rows[2], GitLogRow::Commit(_)));
}
