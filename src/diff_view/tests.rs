use std::ffi::OsString;
use std::fs;
use std::path::Path;

use eframe::egui::Modifiers;

use crate::fonts::FontCatalogState;
use crate::syntax::{selectable_syntaxes, PLAIN_TEXT_SYNTAX_NAME};
use crate::theme::DiffColorStrength;

use super::bars::{
    drag_pane_split, font_size_options, format_font_size, wrap_toolbar_label, wrap_width_options,
    DIFF_FONT_SIZE_PRESETS,
};
use super::link_map::{chunk_visual, move_jump_icon, MiniButtonIcon, LINK_MAP_WIDTH};
use super::loader::match_worktree_file;
use super::*;

struct TestAppearance {
    theme: ThemeId,
    diff_color_strength: DiffColorStrength,
    font_family: Option<String>,
    font_size: f32,
    wrap_lines: bool,
    wrap_to_window: bool,
    wrap_width: usize,
    syntax_highlight: bool,
    pane_splits: crate::settings::DiffPaneSplits,
    font_catalog: FontCatalogState,
    markdown_cache: crate::markdown_view::MarkdownCache,
}

impl Default for TestAppearance {
    fn default() -> Self {
        Self {
            theme: ThemeId::Dark,
            diff_color_strength: DiffColorStrength::default(),
            font_family: None,
            font_size: 13.0,
            wrap_lines: false,
            wrap_to_window: false,
            wrap_width: 100,
            syntax_highlight: true,
            pane_splits: crate::settings::DiffPaneSplits::default(),
            font_catalog: FontCatalogState::default(),
            markdown_cache: crate::markdown_view::MarkdownCache::default(),
        }
    }
}

impl TestAppearance {
    fn borrow(&mut self) -> DiffAppearance<'_> {
        DiffAppearance {
            theme: &mut self.theme,
            diff_color_strength: &mut self.diff_color_strength,
            font_family: &mut self.font_family,
            font_size: &mut self.font_size,
            wrap_lines: &mut self.wrap_lines,
            wrap_to_window: &mut self.wrap_to_window,
            wrap_width: &mut self.wrap_width,
            syntax_highlight: &mut self.syntax_highlight,
            pane_splits: &mut self.pane_splits,
            font_catalog: &self.font_catalog,
            markdown_cache: &mut self.markdown_cache,
        }
    }
}

#[test]
fn action_panes_match_meld_directionality() {
    assert_eq!(action_panes_for_chunk_shortcut(2, 0, ChunkShortcut::PushLeft), Some((1, 0)));
    assert_eq!(action_panes_for_chunk_shortcut(2, 1, ChunkShortcut::PushRight), Some((0, 1)));
    // 2-way CopyUp/CopyDown work regardless of which pane currently has focus.
    for focused in [0, 1] {
        assert_eq!(
            action_panes_for_chunk_shortcut(2, focused, ChunkShortcut::CopyLeftUp),
            Some((1, 0))
        );
        assert_eq!(
            action_panes_for_chunk_shortcut(2, focused, ChunkShortcut::CopyLeftDown),
            Some((1, 0))
        );
        assert_eq!(
            action_panes_for_chunk_shortcut(2, focused, ChunkShortcut::CopyRightUp),
            Some((0, 1))
        );
        assert_eq!(
            action_panes_for_chunk_shortcut(2, focused, ChunkShortcut::CopyRightDown),
            Some((0, 1))
        );
    }
    assert_eq!(action_panes_for_chunk_shortcut(2, 1, ChunkShortcut::PullLeft), Some((0, 1)));
    assert_eq!(action_panes_for_chunk_shortcut(2, 0, ChunkShortcut::PullLeft), None);
    assert_eq!(action_panes_for_chunk_shortcut(3, 1, ChunkShortcut::PushLeft), Some((1, 0)));
    assert_eq!(action_panes_for_chunk_shortcut(3, 1, ChunkShortcut::PushRight), Some((1, 2)));
    assert_eq!(action_panes_for_chunk_shortcut(3, 1, ChunkShortcut::CopyLeftUp), Some((1, 0)));
    assert_eq!(action_panes_for_chunk_shortcut(3, 1, ChunkShortcut::CopyRightDown), Some((1, 2)));
    assert_eq!(action_panes_for_chunk_shortcut(3, 1, ChunkShortcut::PullLeft), Some((0, 1)));
    assert_eq!(action_panes_for_chunk_shortcut(3, 1, ChunkShortcut::PullRight), Some((2, 1)));
}

#[test]
fn scroll_lock_edge_ramp_reaches_header_and_footer_insertions() {
    let vh = 200.0;
    let max_y = 800.0;
    assert_eq!(scroll_anchor_bias(0.0, max_y, vh), 0.0);
    assert!((scroll_anchor_bias(70.0, max_y, vh) - 0.35).abs() < 1e-5);
    assert!((scroll_anchor_bias(400.0, max_y, vh) - 0.35).abs() < 1e-5);
    assert_eq!(scroll_anchor_bias(max_y, max_y, vh), 1.0);

    // Header insertion (left: 0..0, right: 0..40): top of left maps to line 0 of right.
    let header_chunks = vec![DiffChunk {
        left: 0..0,
        right: 0..40,
        kind: ChunkKind::Insert,
        conflict: false,
        moved: None,
    }];
    let top_bias = scroll_anchor_bias(0.0, max_y, vh);
    let mapped_top = map_scroll_anchor(&header_chunks, 0.0, true, false);
    assert_eq!(mapped_top, 0.0);
    assert_eq!(mapped_top * 20.0 - vh * top_bias, 0.0);

    // EOF insertion (left: 50..50, right: 50..90): bottom of left reaches line 90 of right.
    let footer_chunks = vec![DiffChunk {
        left: 50..50,
        right: 50..90,
        kind: ChunkKind::Insert,
        conflict: false,
        moved: None,
    }];
    let mapped_bot = map_scroll_anchor(&footer_chunks, 50.0, true, true);
    assert_eq!(mapped_bot, 90.0);
}

#[test]
fn link_map_button_layout_prevents_horizontal_and_vertical_overlaps() {
    let map_rect = Rect::from_min_size(Pos2::new(0.0, 0.0), vec2(LINK_MAP_WIDTH, 400.0));
    let mut left_cursor = SideButtonCursor::new();
    let mut right_cursor = SideButtonCursor::new();

    // 1-line moved Delete followed immediately by 1-line Replace on the left,
    // plus an adjacent 1-line Insert on the right at the same y-range.
    let l1 = layout_side_buttons(map_rect, true, (100.0, 117.0), true, false, false, true, &mut left_cursor);
    let l2 = layout_side_buttons(map_rect, true, (117.0, 134.0), false, false, false, false, &mut left_cursor);
    let r1 = layout_side_buttons(map_rect, false, (100.0, 117.0), true, false, false, true, &mut right_cursor);
    let r2 = layout_side_buttons(map_rect, false, (117.0, 134.0), false, false, false, false, &mut right_cursor);

    let all_rects: Vec<Rect> = [l1, l2, r1, r2]
        .into_iter()
        .flat_map(|l| [l.copy, l.delete, l.move_jump])
        .flatten()
        .collect();
    assert_eq!(all_rects.len(), 8);
    for (i, a) in all_rects.iter().enumerate() {
        assert!(a.left() >= map_rect.left() && a.right() <= map_rect.right());
        for b in &all_rects[i + 1..] {
            assert!(
                !a.intersects(*b),
                "link-map mini buttons must not overlap: {a:?} vs {b:?}"
            );
        }
    }

    // Disjoint unlocked scroll with right_vis above left_vis must iterate in ascending order.
    let mut order = Vec::new();
    for_each_visible_chunk(10..13, 1..4, |idx| order.push(idx));
    assert_eq!(order, vec![1, 2, 3, 10, 11, 12]);
}

#[test]
fn chunk_at_line_matches_ranges_and_empty_anchors() {
    let chunks = vec![
        DiffChunk {
            left: 2..2,
            right: 2..4,
            kind: ChunkKind::Insert,
            conflict: false,
            moved: None,
        },
        DiffChunk {
            left: 6..9,
            right: 8..10,
            kind: ChunkKind::Replace,
            conflict: false,
            moved: None,
        },
    ];
    assert_eq!(chunk_at_line(&chunks, true, 1, 10, true), None);
    assert_eq!(chunk_at_line(&chunks, true, 2, 10, true), Some(0));
    assert_eq!(chunk_at_line(&chunks, true, 6, 10, true), Some(1));
    assert_eq!(chunk_at_line(&chunks, true, 9, 10, true), None);

    let eof_insert = vec![DiffChunk {
        left: 2..2,
        right: 2..3,
        kind: ChunkKind::Insert,
        conflict: false,
        moved: None,
    }];
    assert_eq!(chunk_at_line(&eof_insert, true, 1, 2, false), Some(0));
    assert_eq!(chunk_at_line(&eof_insert, true, 1, 2, true), None);

    // When an empty anchor precedes a non-empty chunk at the same line (as after
    // splitting a partially moved Replace chunk), prefer the non-empty chunk.
    let split_pair = vec![
        DiffChunk {
            left: 0..3,
            right: 0..0,
            kind: ChunkKind::Delete,
            conflict: false,
            moved: None,
        },
        DiffChunk {
            left: 3..3,
            right: 0..4,
            kind: ChunkKind::Insert,
            conflict: false,
            moved: None,
        },
    ];
    assert_eq!(chunk_at_line(&split_pair, false, 0, 10, true), Some(1));
}

#[test]
fn conflict_nav_clusters_spans_merged_entries() {
    let pairs = vec![
        vec![DiffChunk {
            left: 0..2,
            right: 1..3,
            kind: ChunkKind::Replace,
            conflict: true,
            moved: None,
        }],
        vec![DiffChunk {
            left: 2..4,
            right: 2..4,
            kind: ChunkKind::Replace,
            conflict: true,
            moved: None,
        }],
    ];
    let nav_items = vec![(0, 0), (1, 0)];
    assert_eq!(conflict_nav_clusters(3, &pairs, &nav_items), vec![(0, 1)]);
}

fn sync_diff_for_test(tab: &mut FileDiffTab) {
    tab.next_generation += 1;
    tab.min_generation = tab.next_generation;
    let ropes: Vec<_> = tab.panes.iter().map(|p| p.buf.rope().clone()).collect();
    let res = crate::diff_engine::compute_diff(
        tab.next_generation,
        &ropes,
        tab.current_revisions(),
        tab.options.clone(),
    );
    tab.view.applied_generation = res.generation;
    tab.diff_revisions = res.revisions;
    tab.diff_options_applied = res.options;
    tab.view.pairs = res.pairs;
    tab.view.conflict_count = res.three_way_conflict_count;
    tab.diff_pending = false;
    tab.view.rebuild_nav_items(tab.panes.len() == 3);
}

fn make_two_way_tab(ctx: &egui::Context, left: &str, right: &str) -> FileDiffTab {
    let specs = vec![
        PaneSpec {
            label: "L".into(),
            path: None,
            save_path: None,
            source: PaneSource::Empty {
                notice: None,
                read_only: false,
            },
            reload_source: None,
        },
        PaneSpec {
            label: "R".into(),
            path: None,
            save_path: None,
            source: PaneSource::Empty {
                notice: None,
                read_only: false,
            },
            reload_source: None,
        },
    ];
    let mut tab = FileDiffTab::new(
        ctx,
        1,
        "L | R".into(),
        specs,
        &FileDiffSettings::default(),
        false,
        Vec::new(),
        &[],
        ThemeId::Dark,
    );
    let empty_mappings = CompiledFiletypeMappings::default();
    tab.panes[0].set_buffer(TextBuffer::from_str_content(left), None, &empty_mappings);
    tab.panes[1].set_buffer(TextBuffer::from_str_content(right), None, &empty_mappings);
    sync_diff_for_test(&mut tab);
    tab
}

#[test]
fn middle_bar_hunk_actions_and_interleaved_edits_undo_and_redo_chronologically() {
    let ctx = egui::Context::default();
    let mut tab = make_two_way_tab(&ctx, "left_a\nsame\nleft_b\n", "right_a\nsame\nright_b\n");
    tab.focused_pane = 0;

    // Apply middle-bar Replace from Left -> Right (modifies pane 1 even though pane 0 was focused).
    assert!(tab.apply_action(HunkAction::Replace {
        pair: 0,
        chunk: 0,
        left_to_right: true,
    }));
    assert_eq!(tab.panes[1].buf.rope().to_string(), "left_a\nsame\nright_b\n");
    assert_eq!(tab.focused_pane, 1);
    assert!(tab.can_undo());

    sync_diff_for_test(&mut tab);

    // Apply middle-bar Delete on Left pane (modifies pane 0).
    assert!(tab.apply_action(HunkAction::Delete {
        pair: 0,
        chunk: 0,
        left_side: true,
    }));
    assert_eq!(tab.panes[0].buf.rope().to_string(), "left_a\nsame\n");
    assert_eq!(tab.focused_pane, 0);

    // Undo reverses pane 0 Delete first, then pane 1 Replace in exact reverse order.
    assert!(tab.undo_last());
    assert_eq!(tab.panes[0].buf.rope().to_string(), "left_a\nsame\nleft_b\n");
    assert_eq!(tab.focused_pane, 0);
    assert!(tab.can_undo());
    assert!(tab.can_redo());

    assert!(tab.undo_last());
    assert_eq!(tab.panes[1].buf.rope().to_string(), "right_a\nsame\nright_b\n");
    assert_eq!(tab.focused_pane, 1);
    assert!(!tab.can_undo());
    assert!(tab.can_redo());

    // Redo reapplies pane 1 Replace, then pane 0 Delete.
    assert!(tab.redo_last());
    assert_eq!(tab.panes[1].buf.rope().to_string(), "left_a\nsame\nright_b\n");
    assert!(tab.redo_last());
    assert_eq!(tab.panes[0].buf.rope().to_string(), "left_a\nsame\n");
    assert!(!tab.can_redo());
}

#[test]
fn ctrl_z_and_ctrl_y_work_after_middle_bar_action_without_editor_focus() {
    let ctx = egui::Context::default();
    let mut tab = make_two_way_tab(&ctx, "alpha\n", "beta\n");
    let palette = Palette::dark();
    let mut prefs = FileDiffSettings::default();
    let opts = EditorViewOptions::default();

    // Apply middle-bar action modifying right pane.
    assert!(tab.apply_action(HunkAction::Replace {
        pair: 0,
        chunk: 0,
        left_to_right: true,
    }));
    assert_eq!(tab.panes[1].buf.rope().to_string(), "alpha\n");

    // Clear any egui focus and send Ctrl+Z directly.
    tab.needs_focus = false;
    let undo_input = egui::RawInput {
        events: vec![egui::Event::Key {
            key: Key::Z,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::COMMAND,
        }],
        ..Default::default()
    };
    let ext = ExternalEditorConfig {
        use_default_system_editor: true,
        command: String::new(),
    };
    let mut appearance = TestAppearance::default();
    let _ = ctx.run(undo_input, |ctx| {
        egui::CentralPanel::default().show(ctx, |ui| {
            let mut diff_appearance = appearance.borrow();
            tab.show(ui, &mut prefs, &mut diff_appearance, &palette, 0, opts, &ext, true);
        });
    });
    assert_eq!(tab.panes[1].buf.rope().to_string(), "beta\n");
    assert!(tab.can_redo());

    // Send Ctrl+Y to redo.
    let redo_input = egui::RawInput {
        events: vec![egui::Event::Key {
            key: Key::Y,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::COMMAND,
        }],
        ..Default::default()
    };
    let _ = ctx.run(redo_input, |ctx| {
        egui::CentralPanel::default().show(ctx, |ui| {
            let mut diff_appearance = appearance.borrow();
            tab.show(ui, &mut prefs, &mut diff_appearance, &palette, 0, opts, &ext, true);
        });
    });
    assert_eq!(tab.panes[1].buf.rope().to_string(), "alpha\n");
}

#[test]
fn undo_respects_find_focus_settings_modal_swap_and_interleaved_typing() {
    let ctx = egui::Context::default();
    let mut tab = make_two_way_tab(&ctx, "one\n", "two\n");
    let palette = Palette::dark();
    let mut prefs = FileDiffSettings::default();
    let opts = EditorViewOptions::default();

    // Interleaved edits across panes break coalescing so each pane step undoes separately.
    let mut last_pane: Option<usize> = None;
    let mut edit_pane = |tab: &mut FileDiffTab, pane_idx: usize, ch: &str| {
        if last_pane != Some(pane_idx) {
            tab.panes[pane_idx].buf.break_undo_coalescing();
        }
        let pos = tab.panes[pane_idx].cursor;
        let c = tab.panes[pane_idx].buf.pos_to_char(pos);
        tab.panes[pane_idx].cursor = tab.panes[pane_idx].buf.replace_chars(
            c..c,
            ch,
            pos,
            None,
            crate::text_buf::EditGroup::InsertWord,
        );
        tab.record_pane_edit(pane_idx);
        last_pane = Some(pane_idx);
    };

    edit_pane(&mut tab, 0, "A");
    edit_pane(&mut tab, 1, "B");
    edit_pane(&mut tab, 0, "C");
    assert_eq!(tab.panes[0].buf.rope().to_string(), "ACone\n");
    assert_eq!(tab.panes[1].buf.rope().to_string(), "Btwo\n");

    // Ctrl+Z while shortcuts are disabled (e.g. Settings open) must not touch buffers or history.
    let ctrl_z = || egui::RawInput {
        events: vec![egui::Event::Key {
            key: Key::Z,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::COMMAND,
        }],
        ..Default::default()
    };
    let ext = ExternalEditorConfig {
        use_default_system_editor: true,
        command: String::new(),
    };
    let mut appearance = TestAppearance::default();
    let _ = ctx.run(ctrl_z(), |ctx| {
        egui::CentralPanel::default().show(ctx, |ui| {
            let mut diff_appearance = appearance.borrow();
            tab.show(ui, &mut prefs, &mut diff_appearance, &palette, 0, opts, &ext, false);
        });
    });
    assert_eq!(tab.panes[0].buf.rope().to_string(), "ACone\n");

    // Swapping panes remaps undo_history targets cleanly.
    tab.swap_left_and_right_panes();
    assert_eq!(tab.panes[1].buf.rope().to_string(), "ACone\n");
    assert!(tab.undo_last());
    assert_eq!(tab.panes[1].buf.rope().to_string(), "Aone\n");
    assert!(tab.undo_last());
    assert_eq!(tab.panes[0].buf.rope().to_string(), "two\n");
    assert!(tab.undo_last());
    assert_eq!(tab.panes[1].buf.rope().to_string(), "one\n");

    // No-op apply_hunk leaves redo_history intact.
    assert!(tab.can_redo());
    assert!(!tab.panes[1].apply_hunk(0..1, "one\n"));
    assert!(tab.can_redo());
}

#[test]
fn find_replace_save_as_and_meld_shortcuts_work() {
    let ctx = egui::Context::default();
    let mut tab = make_two_way_tab(&ctx, "foo bar foo\nbaz FOO\n", "other\n");
    let palette = Palette::for_theme(ThemeId::Dark);
    let mut prefs = FileDiffSettings::default();
    let opts = EditorViewOptions::default();
    let ext = ExternalEditorConfig {
        use_default_system_editor: true,
        command: String::new(),
    };

    // Ctrl+H opens Find & Replace bar.
    let send_key = |ctx: &egui::Context, tab: &mut FileDiffTab, prefs: &mut FileDiffSettings, mods: Modifiers, key: Key| {
        let input = egui::RawInput {
            events: vec![egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: mods,
            }],
            ..Default::default()
        };
        let mut appearance = TestAppearance::default();
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let mut diff_appearance = appearance.borrow();
                tab.show(ui, prefs, &mut diff_appearance, &palette, 0, opts, &ext, true);
            });
        });
    };

    send_key(&ctx, &mut tab, &mut prefs, Modifiers::COMMAND, Key::H);
    assert!(tab.find_open);
    assert!(tab.find_replace_mode);

    // Single replace selects first match on initial call, then replaces on next call.
    tab.find_query = "foo".into();
    tab.replace_query = "qux".into();
    tab.find_case_sensitive = false;
    tab.focused_pane = 0;
    tab.replace_one();
    assert_eq!(tab.panes[0].buf.rope().to_string(), "foo bar foo\nbaz FOO\n");
    tab.replace_one();
    assert_eq!(tab.panes[0].buf.rope().to_string(), "qux bar foo\nbaz FOO\n");

    // Replace All replaces remaining matches in one atomic undoable edit.
    tab.replace_all();
    assert_eq!(tab.panes[0].buf.rope().to_string(), "qux bar qux\nbaz qux\n");
    assert!(tab.undo_last());
    assert_eq!(tab.panes[0].buf.rope().to_string(), "qux bar foo\nbaz FOO\n");
    // No-op replace_one / replace_all must preserve redo history across panes.
    assert!(tab.can_redo());
    tab.find_query = "qux".into();
    tab.replace_query = "qux".into();
    tab.find_case_sensitive = true;
    tab.replace_one();
    tab.replace_one();
    tab.replace_all();
    assert!(tab.can_redo());
    assert!(tab.undo_last());
    assert_eq!(tab.panes[0].buf.rope().to_string(), "foo bar foo\nbaz FOO\n");

    // Escape closes Find/Replace first, then cancels an active loader and reschedules diff.
    tab.stop_current_action();
    assert!(!tab.find_open);
    let (_tx, rx) = mpsc::channel();
    tab.clear_diff_state();
    tab.loader_rx = Some(rx);
    tab.panes[0].loading = true;
    tab.stop_current_action();
    assert!(tab.loader_rx.is_none());
    assert!(!tab.panes[0].loading);
    for _ in 0..40 {
        tab.poll_background();
        if !tab.diff_pending && !tab.diff_stale() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!tab.diff_stale());

    // Save As writes to disk and rebinds writable pane path/label/sources.
    let dir = tempfile::tempdir().unwrap();
    let new_path = dir.path().join("saved_copy.rs");
    tab.apply_save_as(0, new_path.clone());
    assert_eq!(std::fs::read_to_string(&new_path).unwrap(), "foo bar foo\nbaz FOO\n");
    assert_eq!(tab.panes[0].path.as_deref(), Some(new_path.as_path()));
    assert_eq!(tab.panes[0].label, "saved_copy.rs");

    // Save As on read-only pane writes copy without making pane writable.
    tab.panes[1].read_only = true;
    let ro_copy = dir.path().join("ro_copy.txt");
    tab.apply_save_as(1, ro_copy.clone());
    assert_eq!(std::fs::read_to_string(&ro_copy).unwrap(), "other\n");
    assert!(tab.panes[1].read_only);
    assert_ne!(tab.panes[1].path.as_deref(), Some(ro_copy.as_path()));

    // Shift+Alt+Left pulls from left pane; Shift+Alt+Right pulls from right pane.
    let mut pull_tab = make_two_way_tab(&ctx, "left_line\n", "right_line\n");
    let _ = ctx.run(egui::RawInput::default(), |ctx| {
        let mut appearance = TestAppearance::default();
        egui::CentralPanel::default().show(ctx, |ui| {
            let mut diff_appearance = appearance.borrow();
            pull_tab.show(ui, &mut prefs, &mut diff_appearance, &palette, 0, opts, &ext, true);
        });
    });
    for _ in 0..40 {
        pull_tab.poll_background();
        if !pull_tab.diff_pending && !pull_tab.view.pairs[0].is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    pull_tab.focused_pane = 1;
    pull_tab.panes[1].cursor = crate::text_buf::Pos { line: 0, col: 0 };
    send_key(
        &ctx,
        &mut pull_tab,
        &mut prefs,
        Modifiers::ALT.plus(Modifiers::SHIFT),
        Key::ArrowLeft,
    );
    assert_eq!(pull_tab.panes[1].buf.rope().to_string(), "left_line\n");

    let mut pull_right_tab = make_two_way_tab(&ctx, "left_v1\n", "right_v2\n");
    let _ = ctx.run(egui::RawInput::default(), |ctx| {
        let mut appearance = TestAppearance::default();
        egui::CentralPanel::default().show(ctx, |ui| {
            let mut diff_appearance = appearance.borrow();
            pull_right_tab.show(ui, &mut prefs, &mut diff_appearance, &palette, 0, opts, &ext, true);
        });
    });
    for _ in 0..40 {
        pull_right_tab.poll_background();
        if !pull_right_tab.diff_pending && !pull_right_tab.view.pairs[0].is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    pull_right_tab.focused_pane = 0;
    pull_right_tab.panes[0].cursor = crate::text_buf::Pos { line: 0, col: 0 };
    send_key(
        &ctx,
        &mut pull_right_tab,
        &mut prefs,
        Modifiers::ALT.plus(Modifiers::SHIFT),
        Key::ArrowRight,
    );
    assert_eq!(pull_right_tab.panes[0].buf.rope().to_string(), "right_v2\n");

    // 3-way Alt+\ swaps left (0) and right (2) panes while keeping middle (1)
    // and remapping any pending save_as_rx pane index; Ctrl+I jumps to previous conflict.
    let specs = ["L", "M", "R"]
        .into_iter()
        .map(|lbl| PaneSpec {
            label: lbl.into(),
            path: None,
            save_path: None,
            source: PaneSource::Empty {
                notice: None,
                read_only: false,
            },
            reload_source: None,
        })
        .collect();
    let mut tab3 = FileDiffTab::new(
        &ctx,
        77,
        "L | M | R".into(),
        specs,
        &prefs,
        false,
        Vec::new(),
        &[],
        ThemeId::Dark,
    );
    let empty_mappings = CompiledFiletypeMappings::default();
    tab3.panes[0].set_buffer(TextBuffer::from_str_content("left1\nsame\nleft2\n"), None, &empty_mappings);
    tab3.panes[1].set_buffer(TextBuffer::from_str_content("mid1\nsame\nmid2\n"), None, &empty_mappings);
    tab3.panes[2].set_buffer(TextBuffer::from_str_content("right1\nsame\nright2\n"), None, &empty_mappings);
    let (_stx, srx) = mpsc::channel();
    tab3.save_as_rx = Some((0, srx));
    tab3.focused_pane = 0;
    tab3.swap_left_and_right_panes();
    assert_eq!(tab3.panes[0].buf.rope().to_string(), "right1\nsame\nright2\n");
    assert_eq!(tab3.panes[1].buf.rope().to_string(), "mid1\nsame\nmid2\n");
    assert_eq!(tab3.panes[2].buf.rope().to_string(), "left1\nsame\nleft2\n");
    assert_eq!(tab3.focused_pane, 2);
    assert_eq!(tab3.save_as_rx.as_ref().map(|(i, _)| *i), Some(2));
    assert_eq!(tab3.title(), "R | M | L");
    tab3.save_as_rx = None;

    for _ in 0..40 {
        tab3.poll_background();
        if !tab3.diff_pending && tab3.conflict_count() == 2 {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(tab3.conflict_count(), 2);
    tab3.view.active_nav = Some(tab3.view.nav_items.len() - 1);
    send_key(&ctx, &mut tab3, &mut prefs, Modifiers::COMMAND, Key::I);
    assert_eq!(tab3.view.active_nav, Some(0));
}

#[test]
fn reload_confirms_dirty_edits_and_save_detects_external_disk_changes() {
    let ctx = egui::Context::default();
    let dir = tempfile::tempdir().unwrap();
    let left_path = dir.path().join("left.txt");
    let right_path = dir.path().join("right.txt");
    std::fs::write(&left_path, "left v1\n").unwrap();
    std::fs::write(&right_path, "right v1\n").unwrap();

    let specs = vec![
        PaneSpec {
            label: "left.txt".into(),
            path: Some(left_path.clone()),
            save_path: Some(left_path.clone()),
            source: PaneSource::File(left_path.clone()),
            reload_source: None,
        },
        PaneSpec {
            label: "right.txt".into(),
            path: Some(right_path.clone()),
            save_path: Some(right_path.clone()),
            source: PaneSource::File(right_path.clone()),
            reload_source: None,
        },
    ];
    let mut tab = FileDiffTab::new(
        &ctx,
        99,
        "left.txt | right.txt".into(),
        specs,
        &FileDiffSettings::default(),
        false,
        Vec::new(),
        &[],
        ThemeId::Dark,
    );
    for _ in 0..80 {
        tab.poll_background();
        if !tab.is_loading() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!tab.is_loading());
    assert_eq!(tab.panes[0].buf.rope().to_string(), "left v1\n");

    // Dirtying pane 0 causes request_reload to open a confirmation modal instead of discarding edits.
    tab.panes[0].buf.replace_chars(
        0..4,
        "EDIT",
        crate::text_buf::Pos::default(),
        None,
        crate::text_buf::EditGroup::Discrete,
    );
    assert!(tab.has_unsaved_changes());
    tab.request_reload(&ctx);
    assert!(tab.has_modal_open());
    assert!(!tab.is_loading());
    assert_eq!(tab.panes[0].buf.rope().to_string(), "EDIT v1\n");

    // Escape dismisses the reload modal without discarding edits.
    let palette = Palette::dark();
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
        tab.show_modal(ctx, &palette);
    });
    assert!(!tab.has_modal_open());
    assert_eq!(tab.panes[0].buf.rope().to_string(), "EDIT v1\n");

    // Dirty pane still loading must cause save_all to report an error and return false.
    tab.panes[0].loading = true;
    assert!(!tab.save_all());
    assert!(tab
        .status_message
        .as_deref()
        .is_some_and(|m| m.contains("still loading")));
    tab.panes[0].loading = false;

    // External on-disk change triggers save-conflict modal on both save_focused and save_all.
    std::fs::write(&left_path, "external change on disk!\n").unwrap();
    tab.focused_pane = 0;
    tab.save_focused();
    assert!(tab.has_modal_open());
    assert_eq!(
        std::fs::read_to_string(&left_path).unwrap(),
        "external change on disk!\n"
    );
    let _ = ctx.run(esc.clone(), |ctx| {
        tab.show_modal(ctx, &palette);
    });
    assert!(!tab.has_modal_open());

    assert!(!tab.save_all());
    assert!(tab.has_modal_open());
    assert_eq!(
        std::fs::read_to_string(&left_path).unwrap(),
        "external change on disk!\n"
    );

    // When save_path differs from path (--output), reloading a save conflict loads save_path.
    let out_path = dir.path().join("output.txt");
    std::fs::write(&out_path, "external output content\n").unwrap();
    tab.panes[0].save_path = Some(out_path.clone());
    tab.reload_conflict_panes(&ctx, &[0]);
    for _ in 0..80 {
        tab.poll_background();
        if !tab.is_loading() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!tab.is_loading());
    assert_eq!(tab.panes[0].buf.rope().to_string(), "external output content\n");
}

#[test]
fn font_size_dropdown_formats_and_preserves_custom_half_point_sizes() {
    assert_eq!(format_font_size(13.0), "13 pt");
    assert_eq!(format_font_size(13.5), "13.5 pt");

    let standard = font_size_options(13.0);
    assert_eq!(standard.len(), DIFF_FONT_SIZE_PRESETS.len());

    let with_custom = font_size_options(13.5);
    assert_eq!(with_custom.len(), DIFF_FONT_SIZE_PRESETS.len() + 1);
    let idx = with_custom
        .iter()
        .position(|&s| (s - 13.5).abs() < f32::EPSILON)
        .expect("custom size should be inserted");
    assert_eq!(with_custom[idx - 1], 13.0);
    assert_eq!(with_custom[idx + 1], 14.0);
}

#[test]
fn ui_toolbar_starts_collapsed_and_wraps_within_viewport_when_expanded() {
    let ctx = egui::Context::default();
    let mut tab = make_two_way_tab(&ctx, "a\n", "b\n");
    assert!(!tab.is_ui_toolbar_open());
    let palette = Palette::for_theme(ThemeId::HighContrastDark);
    let ext = ExternalEditorConfig {
        use_default_system_editor: true,
        command: String::new(),
    };
    let mut appearance = TestAppearance {
        theme: ThemeId::HighContrastDark,
        font_family: Some("Very Long Custom Monospace Font Family Name Extra Regular".into()),
        ..TestAppearance::default()
    };

    let render_toolbars = |tab: &mut FileDiffTab, appearance: &mut TestAppearance, width: f32| {
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(width, 600.0))),
            ..Default::default()
        };
        let mut rect = Rect::NOTHING;
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                rect = ui
                    .scope(|ui| {
                        let mut diff_appearance = appearance.borrow();
                        tab.show_toolbar(ui, &mut diff_appearance, &palette, &ext);
                        if tab.ui_toolbar_open {
                            tab.show_ui_toolbar(ui, &mut diff_appearance, &palette);
                        }
                    })
                    .response
                    .rect;
            });
        });
        rect
    };

    // Collapsed at default width fits cleanly within viewport and takes less height than expanded.
    let collapsed_wide = render_toolbars(&mut tab, &mut appearance, 1360.0);
    assert!(
        collapsed_wide.right() <= 1361.0,
        "collapsed toolbar overflowed 1360px: {collapsed_wide:?}"
    );

    tab.ui_toolbar_open = true;
    let expanded_wide = render_toolbars(&mut tab, &mut appearance, 1360.0);
    assert!(
        expanded_wide.right() <= 1361.0,
        "expanded toolbars overflowed 1360px: {expanded_wide:?}"
    );
    assert!(
        expanded_wide.height() > collapsed_wide.height() + 10.0,
        "expanding UI toolbar should add the second toolbar row: collapsed={collapsed_wide:?}, expanded={expanded_wide:?}"
    );

    // At narrow widths (e.g. 520px), the expanded UI toolbar wraps instead of overflowing.
    let expanded_narrow = render_toolbars(&mut tab, &mut appearance, 520.0);
    assert!(
        expanded_narrow.right() <= 521.0,
        "expanded toolbars overflowed 520px: {expanded_narrow:?}"
    );
    assert!(
        expanded_narrow.height() > expanded_wide.height() + 10.0,
        "expected narrow viewport to wrap toolbar controls: wide={expanded_wide:?}, narrow={expanded_narrow:?}"
    );
}

#[test]
fn diff_toast_escape_dismisses_and_repeated_action_resets_timer() {
    let ctx = egui::Context::default();
    let mut tab = make_two_way_tab(&ctx, "a\n", "b\n");
    let palette = Palette::for_theme(ThemeId::Light);
    let run_toast_at = |tab: &mut FileDiffTab, time: f64| {
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(800.0, 600.0))),
                time: Some(time),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let anchor_rect = ui.available_rect_before_wrap();
                    tab.show_toast(ui, anchor_rect, &palette);
                });
            },
        );
    };

    // First save_focused on a pathless pane sets "Focused pane is read-only or has no file path.".
    tab.save_focused();
    let first_msg = tab.status_message.clone();
    assert!(first_msg.is_some());
    run_toast_at(&mut tab, 1.0);

    // Repeating the identical action at t=4.5 bumps the toast deadline to t=9.5.
    tab.save_focused();
    assert_eq!(tab.status_message, first_msg);
    run_toast_at(&mut tab, 4.5);
    run_toast_at(&mut tab, 7.0);
    assert_eq!(
        tab.status_message, first_msg,
        "repeating the same action within timeout should reset toast expiry"
    );

    // Escape dismisses the visible status toast.
    tab.stop_current_action();
    assert!(
        tab.status_message.is_none(),
        "Escape (stop_current_action) should dismiss visible status toast"
    );
}

#[test]
fn diff_toolbar_status_wraps_instead_of_overlapping_controls() {
    let ctx = egui::Context::default();
    let mut tab = make_two_way_tab(
        &ctx,
        "a\n1\nb\n2\nc\n3\nd\n4\n",
        "a\nX\nb\nY\nc\nZ\nd\nW\n",
    );
    tab.view.active_nav = Some(0);
    tab.diff_elapsed_ms = 0.9;

    let palette = Palette::for_theme(ThemeId::Light);
    let ext = ExternalEditorConfig {
        use_default_system_editor: true,
        command: String::new(),
    };
    let mut appearance = TestAppearance::default();

    let render_and_assert_no_overlap =
        |ctx: &egui::Context,
         tab: &mut FileDiffTab,
         appearance: &mut TestAppearance,
         width: f32,
         label: &str| {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(width, 600.0))),
                time: Some(1.0),
                ..Default::default()
            };
            let has_toast = tab.status_message.is_some();
            let output = crate::status_ui::run_with_toast_pass(
                ctx,
                input,
                || has_toast,
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let anchor_rect = ui.available_rect_before_wrap();
                        let mut diff_appearance = appearance.borrow();
                        tab.show_toolbar(ui, &mut diff_appearance, &palette, &ext);
                        tab.show_toast(ui, anchor_rect, &palette);
                    });
                },
            );
            let texts = crate::status_ui::collect_rendered_text_rects(&output.shapes);
            crate::status_ui::assert_no_text_overlap_or_overflow(&texts, width, label);
            texts
        };

    // Sweep across narrow, boundary (1px steps), and wide widths for both collapsed ("UI >")
    // and expanded ("UI v") toolbar states: controls and diff summary must never overlap.
    for ui_open in [false, true] {
        tab.ui_toolbar_open = ui_open;
        let toggle_label = if ui_open { "UI v" } else { "UI >" };
        let mut saw_inline = false;
        let mut saw_wrapped = false;
        let sweep_widths = (360..=1800).step_by(8).chain(1240..=1420);
        for width_i in sweep_widths {
            let width = width_i as f32;
            let texts =
                render_and_assert_no_overlap(&ctx, &mut tab, &mut appearance, width, toggle_label);
            let ui_rect = texts
                .iter()
                .find(|(t, _)| t == toggle_label)
                .map(|(_, r)| *r)
                .expect("expected UI toggle label");
            let summary_rect = texts
                .iter()
                .find(|(t, _)| t.contains("diffs (0.9 ms)"))
                .map(|(_, r)| *r)
                .expect("expected diff summary label");
            if (summary_rect.center().y - ui_rect.center().y).abs() < 4.0 {
                saw_inline = true;
                assert!(
                    summary_rect.left() > ui_rect.right(),
                    "width={width}: inline summary {summary_rect:?} must sit right of {toggle_label} {ui_rect:?}"
                );
            } else {
                saw_wrapped = true;
                assert!(
                    summary_rect.top() >= ui_rect.bottom() - 1.0,
                    "width={width}: wrapped summary {summary_rect:?} must sit below {toggle_label} {ui_rect:?}"
                );
            }
        }
        assert!(
            saw_inline && saw_wrapped,
            "{toggle_label}: sweep should cover both inline and wrapped layouts: inline={saw_inline}, wrapped={saw_wrapped}"
        );
    }
    tab.ui_toolbar_open = false;

    // Long status messages and narrow viewports must also avoid overlapping controls or overflowing.
    tab.status_message =
        Some("Copied full path: /home/example/workspace/project/src/diff_view/mod.rs".into());
    for width in [260.0, 360.0, 520.0, 960.0, 1360.0, 1800.0] {
        let texts = render_and_assert_no_overlap(
            &ctx,
            &mut tab,
            &mut appearance,
            width,
            "long status_message",
        );
        assert!(
            texts.iter().any(|(t, _)| t.contains("Copied")),
            "width={width}: expected status_message text to render"
        );
    }
    tab.status_message = None;

    // LFS fetching state (spinner + label + Cancel button, both alone and with status_message)
    // must never overlap controls and must cover inline, single-row wrapped, and primary-wrapped modes.
    let (_hold_tx, hold_rx) = mpsc::channel();
    tab.panes[0].loading = true;
    tab.loader_rx = Some(hold_rx);
    tab.loader_fetching_lfs = true;
    let mut lfs_inline = false;
    let mut lfs_wrapped = false;
    let spinner_w = ctx.style().spacing.interact_size.y;
    for width in [165.0, 220.0, 360.0, 640.0, 1280.0, 1400.0, 1500.0, 1800.0] {
        let texts = render_and_assert_no_overlap(&ctx, &mut tab, &mut appearance, width, "lfs");
        assert!(
            texts.iter().any(|(t, _)| t == "Cancel"),
            "width={width}: expected Cancel button label"
        );
        let fetching_rect = texts
            .iter()
            .find(|(t, _)| t.contains("Fetching"))
            .map(|(_, r)| *r)
            .expect("expected Fetching LFS... label");
        let ui_rect = texts
            .iter()
            .find(|(t, _)| t == "UI >")
            .map(|(_, r)| *r)
            .expect("expected UI > label");
        if (fetching_rect.center().y - ui_rect.center().y).abs() < 4.0 {
            lfs_inline = true;
            // Spinner sits immediately to the left of "Fetching LFS..." when rendered inline.
            assert!(
                fetching_rect.left() - ui_rect.right() >= spinner_w,
                "width={width}: inline spinner must clear UI > ({ui_rect:?}) before {fetching_rect:?}"
            );
        } else {
            lfs_wrapped = true;
        }
    }
    assert!(
        lfs_inline && lfs_wrapped,
        "LFS sweep should cover both inline and wrapped layouts: inline={lfs_inline}, wrapped={lfs_wrapped}"
    );
    tab.status_message = Some("Fetching LFS object (4.2 MB)... (Esc to cancel)".into());
    for width in [165.0, 360.0, 960.0, 1500.0, 1900.0] {
        let _ = render_and_assert_no_overlap(
            &ctx,
            &mut tab,
            &mut appearance,
            width,
            "lfs + status_message",
        );
    }
    tab.status_message = None;

    // Non-LFS loading and diff-pending states across narrow and wide widths.
    tab.loader_fetching_lfs = false;
    for width in [150.0, 360.0, 1340.0, 1800.0] {
        let texts =
            render_and_assert_no_overlap(&ctx, &mut tab, &mut appearance, width, "loading");
        assert!(
            texts.iter().any(|(t, _)| t.contains("Loading")),
            "width={width}: expected Loading... label"
        );
    }
    tab.panes[0].loading = false;
    tab.loader_rx = None;
    tab.diff_pending = true;
    for width in [150.0, 360.0, 1340.0, 1800.0] {
        let texts =
            render_and_assert_no_overlap(&ctx, &mut tab, &mut appearance, width, "diffing");
        assert!(
            texts.iter().any(|(t, _)| t.contains("Diffing")),
            "width={width}: expected Diffing... label"
        );
    }
    tab.diff_pending = false;

    // 3-way conflict summary (including ultra-narrow primary-wrapped width).
    let specs3 = vec![
        PaneSpec {
            label: "L".into(),
            path: None,
            save_path: None,
            source: PaneSource::Empty {
                notice: None,
                read_only: false,
            },
            reload_source: None,
        },
        PaneSpec {
            label: "M".into(),
            path: None,
            save_path: None,
            source: PaneSource::Empty {
                notice: None,
                read_only: false,
            },
            reload_source: None,
        },
        PaneSpec {
            label: "R".into(),
            path: None,
            save_path: None,
            source: PaneSource::Empty {
                notice: None,
                read_only: false,
            },
            reload_source: None,
        },
    ];
    let mut tab3 = FileDiffTab::new(
        &ctx,
        2,
        "L | M | R".into(),
        specs3,
        &FileDiffSettings::default(),
        false,
        Vec::new(),
        &[],
        ThemeId::Light,
    );
    let empty_mappings = CompiledFiletypeMappings::default();
    tab3.panes[0].set_buffer(
        TextBuffer::from_str_content("left1\ncommon\nleft2\n"),
        None,
        &empty_mappings,
    );
    tab3.panes[1].set_buffer(
        TextBuffer::from_str_content("base1\ncommon\nbase2\n"),
        None,
        &empty_mappings,
    );
    tab3.panes[2].set_buffer(
        TextBuffer::from_str_content("right1\ncommon\nright2\n"),
        None,
        &empty_mappings,
    );
    sync_diff_for_test(&mut tab3);
    assert!(tab3.conflict_count() > 0, "expected 3-way conflicts");
    for width in [170.0, 360.0, 1280.0, 1450.0, 1800.0] {
        let texts =
            render_and_assert_no_overlap(&ctx, &mut tab3, &mut appearance, width, "conflicts");
        assert!(
            texts.iter().any(|(t, _)| t.contains("conflict(s)")),
            "width={width}: expected conflict count label"
        );
    }

    // Real production UI font scaling path must also wrap cleanly with no overlap.
    let scaled_ctx = egui::Context::default();
    crate::fonts::apply_ui_font_size(&scaled_ctx, 20.0);
    for width_i in (500..=2100).step_by(24) {
        let _ = render_and_assert_no_overlap(
            &scaled_ctx,
            &mut tab,
            &mut appearance,
            width_i as f32,
            "scaled UI font",
        );
    }
}

#[test]
fn wrap_toolbar_helpers_format_labels_and_preserve_custom_widths() {
    assert_eq!(wrap_toolbar_label(false, false, 100), "Wrap: Off");
    assert_eq!(wrap_toolbar_label(false, true, 100), "Wrap: Off");
    assert_eq!(wrap_toolbar_label(true, true, 100), "Wrap: Window");
    assert_eq!(wrap_toolbar_label(true, false, 100), "Wrap: 100");
    assert_eq!(wrap_toolbar_label(true, false, 72), "Wrap: 72");

    assert_eq!(wrap_width_options(100), vec![80, 100, 120, 160]);
    assert_eq!(wrap_width_options(72), vec![72, 80, 100, 120, 160]);
    assert_eq!(wrap_width_options(140), vec![80, 100, 120, 140, 160]);
    assert_eq!(wrap_width_options(200), vec![80, 100, 120, 160, 200]);
}

#[test]
fn wrap_to_window_tracks_viewport_width_and_keeps_panes_aligned() {
    let ctx = egui::Context::default();
    let long_line = format!("{}\n", "a".repeat(200));
    // Asymmetric line counts (1 line vs 1001 lines) produce different gutter digit widths;
    // both panes must still share one column width so identical lines wrap identically.
    let right_text = format!("{long_line}{}", "x\n".repeat(1000));
    let mut tab = make_two_way_tab(&ctx, &long_line, &right_text);
    let palette = Palette::dark();
    let mut prefs = FileDiffSettings::default();
    let opts = EditorViewOptions::default();
    let ext = ExternalEditorConfig {
        use_default_system_editor: true,
        command: String::new(),
    };
    let mut appearance = TestAppearance {
        wrap_lines: true,
        wrap_to_window: true,
        wrap_width: 100,
        ..TestAppearance::default()
    };

    let mut run_at = |tab: &mut FileDiffTab, appearance: &mut TestAppearance, width: f32| {
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(width, 600.0))),
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let mut diff_appearance = appearance.borrow();
                tab.show(ui, &mut prefs, &mut diff_appearance, &palette, 0, opts, &ext, true);
            });
        });
        let cols: Vec<usize> = tab
            .last_wrap_width
            .iter()
            .map(|w| w.expect("wrap width should be active"))
            .collect();
        assert_eq!(cols[0], cols[1], "evenly split panes should share one wrap width");
        cols[0]
    };

    let narrow_cols = run_at(&mut tab, &mut appearance, 760.0);
    let left_rows_narrow = tab.panes[0].line_to_visual_start(1);
    let right_rows_narrow = tab.panes[1].line_to_visual_start(1);
    assert!(left_rows_narrow > 1);
    assert_eq!(left_rows_narrow, right_rows_narrow);

    let wide_cols = run_at(&mut tab, &mut appearance, 1400.0);
    assert!(
        wide_cols > narrow_cols,
        "expected window-width wrap columns to grow with viewport: narrow={narrow_cols}, wide={wide_cols}"
    );
    assert_eq!(
        tab.panes[0].line_to_visual_start(1),
        tab.panes[1].line_to_visual_start(1)
    );

    // Shrinking back to narrow recomputes the exact narrow width and resets horizontal scroll.
    tab.panes[0].set_scroll_x(120.0);
    let shrunk_cols = run_at(&mut tab, &mut appearance, 760.0);
    assert_eq!(shrunk_cols, narrow_cols);
    assert_eq!(tab.panes[0].scroll_x, 0.0);
}

#[test]
fn wrap_to_window_uses_each_panes_own_width_for_uneven_split() {
    let ctx = egui::Context::default();
    let long_line = format!("{}\n", "a".repeat(400));
    let mut tab = make_two_way_tab(&ctx, &long_line, &long_line);
    let palette = Palette::dark();
    let mut prefs = FileDiffSettings::default();
    let opts = EditorViewOptions::default();
    let ext = ExternalEditorConfig {
        use_default_system_editor: true,
        command: String::new(),
    };
    let mut appearance = TestAppearance {
        wrap_lines: true,
        wrap_to_window: true,
        wrap_width: 100,
        ..TestAppearance::default()
    };
    appearance.pane_splits.set(2, &[0.3]);

    let input = egui::RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1400.0, 600.0))),
        ..Default::default()
    };
    let _ = ctx.run(input, |ctx| {
        egui::CentralPanel::default().show(ctx, |ui| {
            let mut diff_appearance = appearance.borrow();
            tab.show(ui, &mut prefs, &mut diff_appearance, &palette, 0, opts, &ext, true);
        });
    });

    let left = tab.last_wrap_width[0].expect("left wrap width should be active");
    let right = tab.last_wrap_width[1].expect("right wrap width should be active");
    assert!(right > left * 2, "wider pane should wrap at more columns: left={left}, right={right}");
    assert!(tab.panes[1].line_to_visual_start(1) < tab.panes[0].line_to_visual_start(1));
}

fn run_git_test(dir: &Path, args: &[&str]) {
    #[cfg(windows)]
    let null_config = "NUL";
    #[cfg(not(windows))]
    let null_config = "/dev/null";
    let status = std::process::Command::new("git")
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", null_config)
        .args(args)
        .status()
        .expect("git command should run");
    assert!(status.success(), "git {args:?} failed");
}

fn wait_for_tab_load(tab: &mut FileDiffTab) {
    for _ in 0..200 {
        tab.poll_background();
        if !tab.is_loading() {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("timed out waiting for FileDiffTab background load");
}

#[test]
fn git_blob_right_pane_binds_to_matching_worktree_for_edited_new_and_staged_files() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    run_git_test(root, &["init", "-q"]);
    run_git_test(root, &["config", "user.email", "test@example.com"]);
    run_git_test(root, &["config", "user.name", "Test"]);

    std::fs::write(root.join("edited.txt"), "v1\n").unwrap();
    std::fs::write(root.join("diverged.txt"), "base\n").unwrap();
    std::fs::write(root.join("staged.txt"), "stage base\n").unwrap();
    std::fs::write(root.join("bin.dat"), b"old\x00bin").unwrap();
    std::fs::write(root.join("latin1.txt"), b"old\xfftext\n").unwrap();
    run_git_test(root, &["add", "."]);
    run_git_test(root, &["commit", "-q", "-m", "initial"]);

    std::fs::write(root.join("edited.txt"), "v2\n").unwrap();
    std::fs::write(root.join("added.txt"), "brand new\n").unwrap();
    std::fs::write(root.join("empty.txt"), "").unwrap();
    std::fs::write(root.join("diverged.txt"), "committed\n").unwrap();
    std::fs::write(root.join("bin.dat"), b"new\x00bin").unwrap();
    std::fs::write(root.join("latin1.txt"), b"new\xfftext\n").unwrap();
    run_git_test(root, &["add", "."]);
    run_git_test(root, &["commit", "-q", "-m", "second"]);

    // Diverge one file in the working tree and stage another matching the working tree.
    std::fs::write(root.join("diverged.txt"), "worktree edit\n").unwrap();
    std::fs::write(root.join("staged.txt"), "staged and matching\n").unwrap();
    run_git_test(root, &["add", "staged.txt"]);

    let ctx = egui::Context::default();
    let make_blob_spec = |label: &str, spec: &str, rel: &str, wt_match: bool| PaneSpec {
        label: label.into(),
        path: None,
        save_path: None,
        source: PaneSource::GitBlob {
            repo_root: root.to_path_buf(),
            spec: OsString::from(spec),
            syntax_hint: root.join(rel),
            missing_notice: "Missing".into(),
            worktree_match: wt_match.then(|| root.join(rel)),
        },
        reload_source: None,
    };

    // 1. Edited file matching worktree binds as editable, focuses right pane, saves, and survives reload.
    let mut edited_tab = FileDiffTab::new(
        &ctx,
        201,
        "edited.txt".into(),
        vec![
            make_blob_spec("HEAD~1:edited.txt", "HEAD~1:edited.txt", "edited.txt", false),
            make_blob_spec("HEAD:edited.txt", "HEAD:edited.txt", "edited.txt", true),
        ],
        &FileDiffSettings::default(),
        false,
        Vec::new(),
        &[],
        ThemeId::Dark,
    );
    wait_for_tab_load(&mut edited_tab);
    assert!(edited_tab.panes[0].read_only);
    assert!(!edited_tab.panes[1].read_only);
    assert_eq!(edited_tab.focused_pane, 1);
    assert_eq!(edited_tab.panes[1].label, "HEAD:edited.txt (Worktree)");
    assert_eq!(edited_tab.panes[1].save_path.as_deref(), Some(root.join("edited.txt").as_path()));
    assert!(!edited_tab.panes[1].has_external_disk_change());

    edited_tab.panes[1].buf.replace_chars(
        0..2,
        "v3",
        crate::text_buf::Pos::default(),
        None,
        crate::text_buf::EditGroup::Discrete,
    );
    assert!(edited_tab.save_all());
    assert_eq!(std::fs::read_to_string(root.join("edited.txt")).unwrap(), "v3\n");

    // Reload keeps the pane bound to the working tree with the saved content.
    edited_tab.reload_files(&ctx);
    wait_for_tab_load(&mut edited_tab);
    assert!(!edited_tab.panes[1].read_only);
    assert_eq!(edited_tab.panes[1].label, "HEAD:edited.txt (Worktree)");
    assert_eq!(edited_tab.panes[1].buf.rope().to_string(), "v3\n");

    // External disk edits are detected via the captured DiskStamp.
    std::fs::write(root.join("edited.txt"), "external edit\n").unwrap();
    assert!(edited_tab.panes[1].has_external_disk_change());

    // 2. Newly added file matching worktree also binds as editable.
    let mut added_tab = FileDiffTab::new(
        &ctx,
        202,
        "added.txt".into(),
        vec![
            PaneSpec {
                label: "HEAD~1:added.txt".into(),
                path: None,
                save_path: None,
                source: PaneSource::Empty {
                    notice: Some("File does not exist in HEAD~1.".into()),
                    read_only: true,
                },
                reload_source: None,
            },
            make_blob_spec("HEAD:added.txt", "HEAD:added.txt", "added.txt", true),
        ],
        &FileDiffSettings::default(),
        false,
        Vec::new(),
        &[],
        ThemeId::Dark,
    );
    wait_for_tab_load(&mut added_tab);
    assert!(added_tab.panes[0].read_only);
    assert!(!added_tab.panes[1].read_only);
    assert_eq!(added_tab.focused_pane, 1);
    assert_eq!(added_tab.panes[1].label, "HEAD:added.txt (Worktree)");
    added_tab.panes[1].buf.replace_chars(
        0..5,
        "BRAND",
        crate::text_buf::Pos::default(),
        None,
        crate::text_buf::EditGroup::Discrete,
    );
    assert!(added_tab.save_all());
    assert_eq!(std::fs::read_to_string(root.join("added.txt")).unwrap(), "BRAND new\n");

    // 3. Staged (--cached) file matching worktree binds as editable, tracks its initial
    // DiskStamp before any save/reload, and preserves binding across pane swap.
    let mut staged_tab = FileDiffTab::new(
        &ctx,
        203,
        "staged.txt".into(),
        vec![
            make_blob_spec("HEAD:staged.txt", "HEAD:staged.txt", "staged.txt", false),
            make_blob_spec("INDEX:staged.txt", ":staged.txt", "staged.txt", true),
        ],
        &FileDiffSettings::default(),
        false,
        Vec::new(),
        &[],
        ThemeId::Dark,
    );
    wait_for_tab_load(&mut staged_tab);
    assert!(staged_tab.panes[0].read_only);
    assert!(!staged_tab.panes[1].read_only);
    assert_eq!(staged_tab.focused_pane, 1);
    assert_eq!(staged_tab.panes[1].label, "INDEX:staged.txt (Worktree)");
    assert!(!staged_tab.panes[1].has_external_disk_change());
    std::fs::write(root.join("staged.txt"), "external modification\n").unwrap();
    assert!(staged_tab.panes[1].has_external_disk_change());
    staged_tab.swap_left_and_right_panes();
    assert!(!staged_tab.panes[0].read_only);
    assert!(staged_tab.panes[1].read_only);
    assert_eq!(staged_tab.focused_pane, 0);
    assert_eq!(staged_tab.panes[0].label, "INDEX:staged.txt (Worktree)");

    // 4. Empty (0-byte) newly added file matching worktree binds as editable.
    let mut empty_tab = FileDiffTab::new(
        &ctx,
        204,
        "empty.txt".into(),
        vec![
            PaneSpec {
                label: "HEAD~1:empty.txt".into(),
                path: None,
                save_path: None,
                source: PaneSource::Empty {
                    notice: Some("File does not exist in HEAD~1.".into()),
                    read_only: true,
                },
                reload_source: None,
            },
            make_blob_spec("HEAD:empty.txt", "HEAD:empty.txt", "empty.txt", true),
        ],
        &FileDiffSettings::default(),
        false,
        Vec::new(),
        &[],
        ThemeId::Dark,
    );
    wait_for_tab_load(&mut empty_tab);
    assert!(!empty_tab.panes[1].read_only);
    assert_eq!(empty_tab.panes[1].label, "HEAD:empty.txt (Worktree)");

    // 5. Diverged file stays read-only, then upgrades to editable on reload once worktree matches.
    let mut diverged_tab = FileDiffTab::new(
        &ctx,
        205,
        "diverged.txt".into(),
        vec![
            make_blob_spec("HEAD~1:diverged.txt", "HEAD~1:diverged.txt", "diverged.txt", false),
            make_blob_spec("HEAD:diverged.txt", "HEAD:diverged.txt", "diverged.txt", true),
        ],
        &FileDiffSettings::default(),
        false,
        Vec::new(),
        &[],
        ThemeId::Dark,
    );
    wait_for_tab_load(&mut diverged_tab);
    assert!(diverged_tab.panes[1].read_only);
    assert!(diverged_tab.panes[1].save_path.is_none());
    assert_eq!(diverged_tab.panes[1].label, "HEAD:diverged.txt");
    assert_eq!(diverged_tab.focused_pane, 1);

    // Move focus to the read-only left pane before reloading so worktree binding
    // is verified to shift focus back to the newly editable right pane.
    diverged_tab.focused_pane = 0;
    std::fs::write(root.join("diverged.txt"), "committed\n").unwrap();
    diverged_tab.reload_files(&ctx);
    wait_for_tab_load(&mut diverged_tab);
    assert!(!diverged_tab.panes[1].read_only);
    assert_eq!(diverged_tab.panes[1].label, "HEAD:diverged.txt (Worktree)");
    assert_eq!(diverged_tab.focused_pane, 1);

    // 6. Binary and invalid UTF-8 files matching worktree remain read-only and unbound.
    for (id, name) in [(206, "bin.dat"), (207, "latin1.txt")] {
        let mut ro_tab = FileDiffTab::new(
            &ctx,
            id,
            name.into(),
            vec![
                make_blob_spec(&format!("HEAD~1:{name}"), &format!("HEAD~1:{name}"), name, false),
                make_blob_spec(&format!("HEAD:{name}"), &format!("HEAD:{name}"), name, true),
            ],
            &FileDiffSettings::default(),
            false,
            Vec::new(),
            &[],
            ThemeId::Dark,
        );
        wait_for_tab_load(&mut ro_tab);
        assert!(ro_tab.panes[1].read_only, "{name} should stay read-only");
        assert!(ro_tab.panes[1].save_path.is_none(), "{name} should stay unbound");
        assert_eq!(ro_tab.panes[1].label, format!("HEAD:{name}"));
    }
}

#[cfg(unix)]
#[test]
fn match_worktree_file_rejects_symlinks() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("target.txt");
    let link = dir.path().join("link.txt");
    std::fs::write(&target, "same bytes\n").unwrap();
    std::os::unix::fs::symlink(&target, &link).unwrap();

    assert!(match_worktree_file(&target, b"same bytes\n").is_some());
    assert!(match_worktree_file(&link, b"same bytes\n").is_none());
}

#[test]
fn pane_syntax_selection_syncs_all_panes_and_respects_live_filetype_mappings() {
    let ctx = egui::Context::default();
    let specs = vec![
        PaneSpec {
            label: "left.rs".into(),
            path: Some(PathBuf::from("left.rs")),
            save_path: None,
            source: PaneSource::Empty {
                notice: None,
                read_only: false,
            },
            reload_source: None,
        },
        PaneSpec {
            label: "right.bp".into(),
            path: Some(PathBuf::from("right.bp")),
            save_path: None,
            source: PaneSource::Empty {
                notice: None,
                read_only: false,
            },
            reload_source: None,
        },
    ];
    let mut tab = FileDiffTab::new(
        &ctx,
        301,
        "left.rs | right.bp".into(),
        specs,
        &FileDiffSettings::default(),
        false,
        Vec::new(),
        &[],
        ThemeId::Dark,
    );
    let empty_mappings = CompiledFiletypeMappings::default();
    tab.panes[0].set_buffer(TextBuffer::from_str_content("fn main() {}\n"), None, &empty_mappings);
    tab.panes[1].set_buffer(TextBuffer::from_str_content("cc_binary { name: \"a\" }\n"), None, &empty_mappings);

    assert_eq!(tab.panes[0].syntax.syntax_name(), "Rust");
    assert_eq!(tab.panes[1].syntax.syntax_name(), "Android.bp");

    // Live custom filetype mapping updates panes in Auto mode immediately.
    tab.set_filetype_mappings(&[FiletypeMappingRule {
        active: true,
        pattern: "*.bp".into(),
        syntax: "JSON".into(),
    }]);
    assert_eq!(tab.panes[0].syntax.syntax_name(), "Rust");
    assert_eq!(tab.panes[1].syntax.syntax_name(), "JSON");

    // Selecting a syntax syncs both panes together.
    let py_idx = selectable_syntaxes()
        .iter()
        .find(|s| s.name == "Python")
        .expect("Python syntax should exist")
        .index;
    tab.set_syntax_selection(SyntaxSelection::Syntax(py_idx));
    assert_eq!(tab.panes[0].syntax.syntax_name(), "Python");
    assert_eq!(tab.panes[1].syntax.syntax_name(), "Python");

    // Live mapping changes do not override an active manual selection.
    tab.set_filetype_mappings(&[FiletypeMappingRule {
        active: true,
        pattern: "*.bp".into(),
        syntax: "YAML".into(),
    }]);
    assert_eq!(tab.panes[0].syntax.syntax_name(), "Python");
    assert_eq!(tab.panes[1].syntax.syntax_name(), "Python");
    assert_eq!(tab.panes[1].syntax.detected_syntax_name(), "YAML");

    // Switching to Plain Text syncs all panes to Plain Text.
    tab.set_syntax_selection(SyntaxSelection::PlainText);
    assert_eq!(tab.panes[0].syntax.syntax_name(), PLAIN_TEXT_SYNTAX_NAME);
    assert_eq!(tab.panes[1].syntax.syntax_name(), PLAIN_TEXT_SYNTAX_NAME);

    // Switching back to Auto restores each pane's own detected syntax (with updated mappings).
    tab.set_syntax_selection(SyntaxSelection::Auto);
    assert_eq!(tab.panes[0].syntax.syntax_name(), "Rust");
    assert_eq!(tab.panes[1].syntax.syntax_name(), "YAML");

    // Rendering the diff view with pane headers (including with syntax_highlight = false) succeeds cleanly.
    let mut prefs = FileDiffSettings::default();
    let mut appearance = TestAppearance {
        syntax_highlight: false,
        ..TestAppearance::default()
    };
    let palette = Palette::dark();
    let ext = ExternalEditorConfig {
        use_default_system_editor: true,
        command: String::new(),
    };
    let input = egui::RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(960.0, 600.0))),
        ..Default::default()
    };
    let _ = ctx.run(input, |ctx| {
        egui::CentralPanel::default().show(ctx, |ui| {
            let syntax_highlight = appearance.syntax_highlight;
            let mut diff_appearance = appearance.borrow();
            tab.show(
                ui,
                &mut prefs,
                &mut diff_appearance,
                &palette,
                0,
                EditorViewOptions {
                    syntax_highlight,
                    ..EditorViewOptions::default()
                },
                &ext,
                true,
            );
        });
    });

    // Save As rebinds path and updates detected syntax using active custom mappings.
    let dir = tempfile::tempdir().unwrap();
    let saved_path = dir.path().join("renamed.bp");
    tab.apply_save_as(0, saved_path.clone());
    assert_eq!(tab.panes[0].syntax.syntax_name(), "YAML");
    // Under manual override, Save As updates detected_syntax_name without losing override.
    tab.set_syntax_selection(SyntaxSelection::Syntax(py_idx));
    let saved_rs = dir.path().join("renamed.rs");
    tab.apply_save_as(0, saved_rs);
    assert_eq!(tab.panes[0].syntax.syntax_name(), "Python");
    assert_eq!(tab.panes[0].syntax.detected_syntax_name(), "Rust");
}

#[test]
fn open_popup_blocks_editor_keyboard_and_escape_shortcut_and_header_scales_with_ui_font() {
    let ctx = egui::Context::default();
    let mut tab = make_two_way_tab(&ctx, "hello\n", "world\n");
    tab.find_open = true;
    tab.focused_pane = 0;

    let mut prefs = FileDiffSettings::default();
    let mut appearance = TestAppearance::default();
    let palette = Palette::dark();
    let ext = ExternalEditorConfig {
        use_default_system_editor: true,
        command: String::new(),
    };
    let run_frame = |ctx: &egui::Context,
                     tab: &mut FileDiffTab,
                     prefs: &mut FileDiffSettings,
                     appearance: &mut TestAppearance,
                     raw: egui::RawInput| {
        let _ = ctx.run(raw, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let syntax_highlight = appearance.syntax_highlight;
                let mut diff_appearance = appearance.borrow();
                tab.show(
                    ui,
                    prefs,
                    &mut diff_appearance,
                    &palette,
                    0,
                    EditorViewOptions {
                        syntax_highlight,
                        ..EditorViewOptions::default()
                    },
                    &ext,
                    true,
                );
            });
        });
    };

    // Initial frames establish focus on pane 0.
    run_frame(&ctx, &mut tab, &mut prefs, &mut appearance, egui::RawInput::default());
    run_frame(&ctx, &mut tab, &mut prefs, &mut appearance, egui::RawInput::default());

    // Simulate an open dropdown popup (e.g. syntax ComboBox): typing and Escape must not
    // edit the focused buffer or close the find bar.
    let fake_popup_id = Id::new("test_syntax_popup");
    egui::Popup::open_id(&ctx, fake_popup_id);
    let blocked_input = egui::RawInput {
        events: vec![
            egui::Event::Text("X".into()),
            egui::Event::Key {
                key: Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            },
        ],
        ..Default::default()
    };
    run_frame(&ctx, &mut tab, &mut prefs, &mut appearance, blocked_input);
    assert_eq!(tab.panes[0].buf.rope().to_string(), "hello\n");
    assert!(tab.find_open, "Escape while a popup was open must not close the find bar");
    egui::Popup::close_all(&ctx);

    // Verify pane header height scales cleanly with large UI font sizes and clips narrow widths.
    let large_ctx = egui::Context::default();
    crate::fonts::apply_ui_font_size(&large_ctx, 28.0);
    let mut editor_rect = Rect::NOTHING;
    let narrow_area = Rect::from_min_size(Pos2::ZERO, vec2(280.0, 200.0));
    let _ = large_ctx.run(
        egui::RawInput {
            screen_rect: Some(narrow_area),
            ..Default::default()
        },
        |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let out = show_pane_header(
                    ui,
                    Id::new("hdr_test"),
                    0,
                    &tab.panes[0],
                    &tab.lfs_states[0],
                    false,
                    false,
                    true,
                    true,
                    false,
                    None,
                    narrow_area,
                    &palette,
                );
                editor_rect = out.editor_rect;
            });
        },
    );
    assert!(
        editor_rect.top() > 28.0,
        "expected pane header height to scale beyond 24px at 28pt UI font, got {}",
        editor_rect.top()
    );
}

#[test]
fn git_blob_pane_uses_syntax_hint_for_live_mappings_and_preserves_manual_selection_on_reload() {
    let ctx = egui::Context::default();
    let dir = tempfile::tempdir().unwrap();
    let file_path = dir.path().join("Android.bp");
    std::fs::write(&file_path, "cc_binary { name: \"demo\" }\n").unwrap();

    let specs = vec![
        PaneSpec {
            label: "HEAD:Android.bp".into(),
            path: None,
            save_path: None,
            source: PaneSource::Empty {
                notice: None,
                read_only: true,
            },
            reload_source: None,
        },
        PaneSpec {
            label: "Android.bp".into(),
            path: Some(file_path.clone()),
            save_path: Some(file_path.clone()),
            source: PaneSource::File(file_path.clone()),
            reload_source: None,
        },
    ];
    let mut tab = FileDiffTab::new(
        &ctx,
        302,
        "Android.bp".into(),
        specs,
        &FileDiffSettings::default(),
        false,
        Vec::new(),
        &[],
        ThemeId::Dark,
    );
    for _ in 0..80 {
        tab.poll_background();
        if !tab.is_loading() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!tab.is_loading());
    // Simulate a GitBlob pane with path == None and syntax_hint == Some("Android.bp").
    let empty = CompiledFiletypeMappings::default();
    tab.panes[0].set_buffer(
        TextBuffer::from_str_content("cc_binary { name: \"old\" }\n"),
        Some(&file_path),
        &empty,
    );
    assert_eq!(tab.panes[0].path, None);
    assert_eq!(tab.panes[0].syntax.syntax_name(), "Android.bp");

    // Live custom filetype mapping resolves the GitBlob pane via its preserved syntax_hint.
    tab.set_filetype_mappings(&[FiletypeMappingRule {
        active: true,
        pattern: "*.bp".into(),
        syntax: "JSON".into(),
    }]);
    assert_eq!(tab.panes[0].syntax.syntax_name(), "JSON");
    assert_eq!(tab.panes[1].syntax.syntax_name(), "JSON");

    // Manual syntax override survives async file reload.
    let rust_idx = selectable_syntaxes()
        .iter()
        .find(|s| s.name == "Rust")
        .expect("Rust syntax should exist")
        .index;
    tab.set_syntax_selection(SyntaxSelection::Syntax(rust_idx));
    tab.reload_files(&ctx);
    for _ in 0..80 {
        tab.poll_background();
        if !tab.is_loading() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!tab.is_loading());
    assert_eq!(tab.panes[1].syntax.syntax_name(), "Rust");
    assert_eq!(tab.panes[1].syntax.detected_syntax_name(), "JSON");
}

#[test]
fn default_focused_pane_prefers_right_pane_in_two_way_and_middle_in_three_way() {
    let ctx = egui::Context::default();
    let make_tab = |id: u64, read_only_flags: &[bool]| {
        let specs = read_only_flags
            .iter()
            .enumerate()
            .map(|(i, &read_only)| PaneSpec {
                label: format!("P{i}"),
                path: None,
                save_path: None,
                source: PaneSource::Empty {
                    notice: None,
                    read_only,
                },
                reload_source: None,
            })
            .collect();
        FileDiffTab::new(
            &ctx,
            id,
            "focus test".into(),
            specs,
            &FileDiffSettings::default(),
            false,
            Vec::new(),
            &[],
            ThemeId::Dark,
        )
    };

    // 2-way: both editable -> right pane (1).
    let mut both_editable = make_tab(401, &[false, false]);
    assert_eq!(both_editable.focused_pane, 1);

    // Rendering the first frames grants keyboard focus to the right pane.
    let mut prefs = FileDiffSettings::default();
    let mut appearance = TestAppearance::default();
    let palette = Palette::dark();
    let ext = ExternalEditorConfig {
        use_default_system_editor: true,
        command: String::new(),
    };
    let mut run_frame = |raw: egui::RawInput, tab: &mut FileDiffTab| {
        let _ = ctx.run(raw, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let mut diff_appearance = appearance.borrow();
                tab.show(
                    ui,
                    &mut prefs,
                    &mut diff_appearance,
                    &palette,
                    0,
                    EditorViewOptions::default(),
                    &ext,
                    true,
                );
            });
        });
    };
    run_frame(egui::RawInput::default(), &mut both_editable);
    run_frame(egui::RawInput::default(), &mut both_editable);
    run_frame(
        egui::RawInput {
            events: vec![egui::Event::Text("x".into())],
            ..Default::default()
        },
        &mut both_editable,
    );
    assert_eq!(both_editable.focused_pane, 1);
    assert_eq!(both_editable.panes[0].buf.rope().to_string(), "");
    assert_eq!(both_editable.panes[1].buf.rope().to_string(), "x");

    // 2-way: left read-only, right editable -> right pane (1).
    assert_eq!(make_tab(402, &[true, false]).focused_pane, 1);

    // 2-way: both read-only -> right pane (1).
    assert_eq!(make_tab(403, &[true, true]).focused_pane, 1);

    // 2-way: left editable, right read-only -> only editable pane (0).
    assert_eq!(make_tab(404, &[false, true]).focused_pane, 0);

    // 3-way: middle (merged) pane (1) regardless of side editability.
    assert_eq!(make_tab(405, &[false, false, false]).focused_pane, 1);
    assert_eq!(make_tab(406, &[true, false, true]).focused_pane, 1);
}

#[test]
fn editor_context_menu_integrates_undo_redo_paths_and_escape_gating() {
    let ctx = egui::Context::default();
    let mut tab = make_two_way_tab(&ctx, "left text\n", "right text\n");
    tab.panes[1].path = Some(PathBuf::from("/tmp/example/right.rs"));
    tab.panes[1].anchor = Some(crate::text_buf::Pos { line: 0, col: 0 });
    tab.panes[1].cursor = crate::text_buf::Pos { line: 0, col: 5 };
    tab.find_open = true;

    let mut prefs = FileDiffSettings::default();
    let mut appearance = TestAppearance::default();
    let palette = Palette::dark();
    let ext = ExternalEditorConfig {
        use_default_system_editor: true,
        command: String::new(),
    };
    let screen = Rect::from_min_size(Pos2::ZERO, vec2(960.0, 600.0));
    let mut run_frame = |tab: &mut FileDiffTab, events: Vec<egui::Event>| {
        ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let mut diff_appearance = appearance.borrow();
                    tab.show(
                        ui,
                        &mut prefs,
                        &mut diff_appearance,
                        &palette,
                        0,
                        EditorViewOptions::default(),
                        &ext,
                        true,
                    );
                });
            },
        )
    };
    let click_events = |pos: Pos2, button: egui::PointerButton| {
        vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button,
                pressed: true,
                modifiers: Modifiers::NONE,
            },
            egui::Event::PointerButton {
                pos,
                button,
                pressed: false,
                modifiers: Modifiers::NONE,
            },
        ]
    };
    let find_label = |shapes: &[egui::epaint::ClippedShape], label: &str| -> Option<Pos2> {
        fn visit(shape: &egui::epaint::Shape, label: &str) -> Option<Pos2> {
            match shape {
                egui::epaint::Shape::Text(ts) if ts.galley.text() == label => {
                    Some(ts.galley.rect.translate(ts.pos.to_vec2()).center())
                }
                egui::epaint::Shape::Vec(list) => list.iter().find_map(|s| visit(s, label)),
                _ => None,
            }
        }
        shapes.iter().find_map(|cs| visit(&cs.shape, label))
    };

    let _ = run_frame(&mut tab, Vec::new());
    let right_pane_pos = Pos2::new(720.0, 220.0);

    // Right-click opens editor context menu; Escape closes it without closing the Find bar.
    let _ = run_frame(&mut tab, click_events(right_pane_pos, egui::PointerButton::Secondary));
    assert!(tab.editor_context_menu_open);
    let full = run_frame(&mut tab, Vec::new());
    assert!(find_label(&full.shapes, "Cut").is_some());
    let _ = run_frame(
        &mut tab,
        vec![egui::Event::Key {
            key: Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        }],
    );
    assert!(!tab.editor_context_menu_open);
    assert!(tab.find_open, "Escape dismissing editor context menu must not close Find bar");

    // Context menu Cut records into FileDiffTab undo_history, and Undo/Redo reverse & reapply it.
    let full = run_frame(&mut tab, click_events(right_pane_pos, egui::PointerButton::Secondary));
    let cut_pos = find_label(&full.shapes, "Cut").unwrap();
    let _ = run_frame(&mut tab, click_events(cut_pos, egui::PointerButton::Primary));
    assert_eq!(tab.panes[1].buf.rope().to_string(), " text\n");
    assert!(tab.can_undo());

    let full = run_frame(&mut tab, click_events(right_pane_pos, egui::PointerButton::Secondary));
    let undo_pos = find_label(&full.shapes, "Undo").unwrap();
    let _ = run_frame(&mut tab, click_events(undo_pos, egui::PointerButton::Primary));
    assert_eq!(tab.panes[1].buf.rope().to_string(), "right text\n");
    assert!(tab.can_redo());

    let full = run_frame(&mut tab, click_events(right_pane_pos, egui::PointerButton::Secondary));
    let redo_pos = find_label(&full.shapes, "Redo").unwrap();
    let _ = run_frame(&mut tab, click_events(redo_pos, egui::PointerButton::Primary));
    assert_eq!(tab.panes[1].buf.rope().to_string(), " text\n");

    // Copy File Name and Copy File Full Path copy to clipboard and report status message.
    let full = run_frame(&mut tab, click_events(right_pane_pos, egui::PointerButton::Secondary));
    let name_pos = find_label(&full.shapes, "Copy File Name").unwrap();
    let out_name = run_frame(&mut tab, click_events(name_pos, egui::PointerButton::Primary));
    assert!(out_name
        .platform_output
        .commands
        .iter()
        .any(|c| matches!(c, egui::OutputCommand::CopyText(s) if s == "right.rs")));
    assert_eq!(tab.status_message.as_deref(), Some("Copied file name: right.rs"));

    let full = run_frame(&mut tab, click_events(right_pane_pos, egui::PointerButton::Secondary));
    let path_pos = find_label(&full.shapes, "Copy File Full Path").unwrap();
    let out_path = run_frame(&mut tab, click_events(path_pos, egui::PointerButton::Primary));
    assert!(out_path
        .platform_output
        .commands
        .iter()
        .any(|c| matches!(c, egui::OutputCommand::CopyText(s) if s == "/tmp/example/right.rs")));
    assert_eq!(
        tab.status_message.as_deref(),
        Some("Copied full path: /tmp/example/right.rs")
    );

    // F10 opens the context menu on the focused pane (right.rs), End selects "Copy File Full Path",
    // Enter copies it; when the Find bar is open and focused, F10 does not open the pane menu.
    let key_ev = |key: Key| {
        vec![egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        }]
    };
    let _ = run_frame(&mut tab, key_ev(Key::F10));
    assert!(tab.editor_context_menu_open);
    let _ = run_frame(&mut tab, key_ev(Key::End));
    let out_enter = run_frame(&mut tab, key_ev(Key::Enter));
    assert!(!tab.editor_context_menu_open);
    assert!(out_enter
        .platform_output
        .commands
        .iter()
        .any(|c| matches!(c, egui::OutputCommand::CopyText(s) if s == "/tmp/example/right.rs")));

    // Focus the Find bar via Ctrl+F: F10 must not open an editor context menu while Find is focused.
    let _ = run_frame(
        &mut tab,
        vec![egui::Event::Key {
            key: Key::F,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::COMMAND,
        }],
    );
    let _ = run_frame(&mut tab, vec![]);
    let _ = run_frame(&mut tab, key_ev(Key::F10));
    assert!(
        !tab.editor_context_menu_open,
        "F10 must not open an editor context menu while the Find bar is focused"
    );
}

#[cfg(unix)]
#[test]
fn loader_reports_permission_error_instead_of_treating_inaccessible_file_as_missing() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let locked = dir.path().join("locked");
    fs::create_dir(&locked).unwrap();
    let secret = locked.join("secret.txt");
    fs::write(&secret, "top secret\n").unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();

    // Skip when running as root (CAP_DAC_OVERRIDE bypasses 0o000).
    let can_bypass = fs::metadata(&secret).is_ok();
    if can_bypass {
        let _ = fs::set_permissions(&locked, fs::Permissions::from_mode(0o700));
        return;
    }

    let ctx = egui::Context::default();
    let (rx, _cancel) = spawn_file_loader(
        ctx,
        vec![LoadJob {
            index: 0,
            source: PaneSource::File(secret.clone()),
            lfs_mode: LfsLoadMode::DetectOnly,
            is_reload: false,
            confirmed_discard: false,
        }],
    );
    let loaded = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let _ = fs::set_permissions(&locked, fs::Permissions::from_mode(0o700));

    assert_eq!(loaded.len(), 1);
    assert!(
        loaded[0].outcome.is_err(),
        "inaccessible file must surface an error rather than opening as a new editable file"
    );
}

#[test]
fn link_chunk_visual_uses_insert_green_for_both_one_sided_directions() {
    let make = |kind: ChunkKind, conflict: bool, moved: Option<crate::diff_engine::ChunkMoveInfo>| DiffChunk {
        left: 0..usize::from(kind != ChunkKind::Insert),
        right: 0..usize::from(kind != ChunkKind::Delete),
        kind,
        conflict,
        moved,
    };
    assert_eq!(link_chunk_visual(&make(ChunkKind::Insert, false, None)), ChunkVisual::Insert);
    assert_eq!(link_chunk_visual(&make(ChunkKind::Delete, false, None)), ChunkVisual::Insert);
    assert_eq!(link_chunk_visual(&make(ChunkKind::Replace, false, None)), ChunkVisual::Replace);
    assert_eq!(link_chunk_visual(&make(ChunkKind::Insert, true, None)), ChunkVisual::Conflict);
    assert_eq!(link_chunk_visual(&make(ChunkKind::Replace, true, None)), ChunkVisual::Conflict);

    let move_info = Some(crate::diff_engine::ChunkMoveInfo {
        partner_chunk: 1,
        move_id: 0,
        edited: false,
    });
    assert_eq!(link_chunk_visual(&make(ChunkKind::Delete, false, move_info)), ChunkVisual::Moved);
    assert_eq!(link_chunk_visual(&make(ChunkKind::Insert, false, move_info)), ChunkVisual::Moved);
    assert_eq!(link_chunk_visual(&make(ChunkKind::Delete, true, move_info)), ChunkVisual::Conflict);
    assert_eq!(chunk_visual(&make(ChunkKind::Delete, false, move_info), true), ChunkVisual::Moved);
    assert_eq!(chunk_visual(&make(ChunkKind::Delete, true, move_info), true), ChunkVisual::Conflict);
}

#[test]
fn fuzzy_moved_chunks_populate_inline_diff_and_decorate_both_sides() {
    let ctx = egui::Context::default();
    let prefs = FileDiffSettings {
        move_detection: MoveDetectionMode::Fuzzy,
        show_inline: true,
        ..FileDiffSettings::default()
    };
    let mut tab = FileDiffTab::new(
        &ctx,
        9901,
        "move-inline-test".into(),
        vec![
            PaneSpec {
                label: "Left".into(),
                path: None,
                save_path: None,
                source: PaneSource::Empty {
                    notice: None,
                    read_only: false,
                },
                reload_source: None,
            },
            PaneSpec {
                label: "Right".into(),
                path: None,
                save_path: None,
                source: PaneSource::Empty {
                    notice: None,
                    read_only: false,
                },
                reload_source: None,
            },
        ],
        &prefs,
        false,
        Vec::new(),
        &[],
        ThemeId::Dark,
    );
    tab.panes[0].set_buffer(
        TextBuffer::from_str_content(
            "fn process_items(items: &[Item]) -> usize {\n\
             \x20   let mut count = 0;\n\
             \x20   for item in items {\n\
             \x20       if item.is_ready() {\n\
             \x20           count += 1;\n\
             \x20       }\n\
             \x20   }\n\
             \x20   count\n\
             }\n\
             fn stay_in_place() {\n\
             \x20   anchor();\n\
             }\n\
             const ANCHOR_END: usize = 1;\n",
        ),
        None,
        &tab.filetype_mappings,
    );
    tab.panes[1].set_buffer(
        TextBuffer::from_str_content(
            "fn stay_in_place() {\n\
             \x20   anchor();\n\
             }\n\
             const ANCHOR_END: usize = 1;\n\
             fn process_ready_items(items: &[Item]) -> usize {\n\
             \x20   let mut total = 0;\n\
             \x20   for item in items {\n\
             \x20       if item.is_ready() {\n\
             \x20           total += 1;\n\
             \x20       }\n\
             \x20   }\n\
             \x20   total\n\
             }\n",
        ),
        None,
        &tab.filetype_mappings,
    );
    sync_diff_for_test(&mut tab);
    assert_eq!(tab.view.moved_pair_count(), 1);
    tab.ensure_inline_for_visible(&[0..14, 0..14]);
    let palette = Palette::for_theme(ThemeId::Dark);
    // Line 0 on left (`process_items`) and line 4 on right (`process_ready_items`)
    // should both have Moved backgrounds and non-empty inline diff spans.
    let left_deco = tab.view.decorate_row(0, 0, false, &palette);
    let right_deco = tab.view.decorate_row(1, 4, false, &palette);
    assert!(left_deco.bg.is_some());
    assert!(right_deco.bg.is_some());
    assert!(!left_deco.inline_spans.is_empty());
    assert!(!right_deco.inline_spans.is_empty());

    // Empty anchors of non-conflicted moved chunks should not emit stray top_marker bars.
    let src_chunk_idx = tab.view.pairs[0]
        .iter()
        .position(|c| c.kind == ChunkKind::Delete && c.moved.is_some())
        .unwrap();
    let move_info = tab.view.pairs[0][src_chunk_idx].moved.unwrap();
    let right_anchor_row = tab.view.pairs[0][src_chunk_idx].right.start;
    let left_anchor_row = tab.view.pairs[0][move_info.partner_chunk].left.start;
    assert_eq!(tab.view.decorate_row(1, right_anchor_row, false, &palette).top_marker, None);
    assert_eq!(tab.view.decorate_row(0, left_anchor_row, false, &palette).top_marker, None);

    // Jumping to the partner chunk activates the same move_id and moves both cursors.
    assert_eq!(
        move_jump_icon(src_chunk_idx, move_info.partner_chunk),
        MiniButtonIcon::ArrowDown
    );
    assert_eq!(
        move_jump_icon(move_info.partner_chunk, src_chunk_idx),
        MiniButtonIcon::ArrowUp
    );

    let partner_nav = tab.view.nav_index_of(0, move_info.partner_chunk).unwrap();
    tab.jump_to_nav(partner_nav);
    assert_eq!(tab.view.active_nav, Some(partner_nav));
    assert_eq!(tab.view.active_move(), Some((0, move_info.move_id)));
    assert_eq!(tab.panes[1].cursor.line, tab.view.pairs[0][move_info.partner_chunk].right.start);

    // Off-screen move clamping stays monotonic and bounded as endpoints scroll past edges.
    let view_rect = Rect::from_min_max(Pos2::new(0.0, 100.0), Pos2::new(46.0, 500.0));
    let mut prev_c0 = f32::NEG_INFINITY;
    let mut prev_c1 = f32::NEG_INFINITY;
    for step in -20..=40 {
        let y0 = step as f32 * 30.0;
        let (c0, c1) = clamp_offscreen_move_span((y0, y0 + 24.0), view_rect);
        assert!(c0 >= prev_c0 && c1 >= prev_c1 && c1 > c0);
        prev_c0 = c0;
        prev_c1 = c1;
    }
}

fn write_lfs_cache_object(repo_root: &Path, oid: &str, bytes: &[u8]) {
    let obj = repo_root
        .join(".git")
        .join("lfs")
        .join("objects")
        .join(&oid[0..2])
        .join(&oid[2..4])
        .join(oid);
    fs::create_dir_all(obj.parent().unwrap()).unwrap();
    fs::write(&obj, bytes).unwrap();
}

fn lfs_pointer_text(oid: &str, size: usize) -> String {
    format!("version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize {size}\n")
}

#[test]
fn lfs_git_blob_and_worktree_pointers_toggle_independently_and_handle_missing_binary_and_save()
{
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    run_git_test(root, &["init", "-q"]);
    run_git_test(root, &["config", "user.name", "Test"]);
    run_git_test(root, &["config", "user.email", "test@example.com"]);

    let oid_old = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let oid_new = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let oid_missing = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
    let oid_bin = "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";

    let content_old = "{\n  \"version\": 1\n}\n";
    let content_new = "{\n  \"version\": 2\n}\n";
    let content_missing = "downloaded later\n";
    let content_bin: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR";

    let ptr_old = lfs_pointer_text(oid_old, content_old.len());
    let ptr_new = lfs_pointer_text(oid_new, content_new.len());
    let ptr_missing = lfs_pointer_text(oid_missing, content_missing.len());
    let ptr_bin = lfs_pointer_text(oid_bin, content_bin.len());

    fs::write(root.join("data.json"), &ptr_old).unwrap();
    fs::write(root.join("missing.txt"), &ptr_missing).unwrap();
    fs::write(root.join("image.png"), &ptr_bin).unwrap();
    run_git_test(root, &["add", "."]);
    run_git_test(root, &["commit", "-q", "-m", "init lfs pointers"]);

    // Working tree `data.json` has a different unsmudged LFS pointer.
    fs::write(root.join("data.json"), &ptr_new).unwrap();
    write_lfs_cache_object(root, oid_old, content_old.as_bytes());
    write_lfs_cache_object(root, oid_new, content_new.as_bytes());
    write_lfs_cache_object(root, oid_bin, content_bin);

    let ctx = egui::Context::default();
    let mut tab = FileDiffTab::new(
        &ctx,
        9910,
        "HEAD <> data.json".into(),
        vec![
            PaneSpec {
                label: "HEAD:data.json".into(),
                path: None,
                save_path: None,
                source: PaneSource::GitBlob {
                    repo_root: root.to_path_buf(),
                    spec: OsString::from("HEAD:data.json"),
                    syntax_hint: root.join("data.json"),
                    missing_notice: "Missing".into(),
                    worktree_match: None,
                },
                reload_source: None,
            },
            PaneSpec {
                label: "data.json".into(),
                path: Some(root.join("data.json")),
                save_path: Some(root.join("data.json")),
                source: PaneSource::File(root.join("data.json")),
                reload_source: None,
            },
        ],
        &FileDiffSettings::default(),
        false,
        Vec::new(),
        &[],
        ThemeId::Dark,
    );
    wait_for_tab_load(&mut tab);

    // Both panes default to showing raw LFS pointers (non-persisted, unchecked).
    assert!(tab.lfs_states[0].info.is_some());
    assert!(tab.lfs_states[1].info.is_some());
    assert!(!tab.lfs_states[0].showing_content);
    assert!(!tab.lfs_states[1].showing_content);
    assert_eq!(tab.panes[0].buf.rope().to_string(), ptr_old);
    assert_eq!(tab.panes[1].buf.rope().to_string(), ptr_new);
    assert!(tab.panes[0].read_only);
    assert!(!tab.panes[1].read_only);

    // Toggling pane 0 ON resolves only pane 0 (independent per pane) and keeps JSON syntax.
    tab.toggle_pane_lfs_content(&ctx, 0, true);
    wait_for_tab_load(&mut tab);
    assert!(tab.lfs_states[0].showing_content);
    assert!(!tab.lfs_states[1].showing_content);
    assert_eq!(tab.panes[0].buf.rope().to_string(), content_old);
    assert_eq!(tab.panes[1].buf.rope().to_string(), ptr_new);
    assert!(tab.panes[0].read_only);
    assert!(!tab.panes[1].read_only);
    assert_eq!(tab.panes[0].syntax.syntax_name(), "JSON");

    // Toggling pane 1 ON resolves the worktree pointer read-only without mutating disk.
    tab.toggle_pane_lfs_content(&ctx, 1, true);
    wait_for_tab_load(&mut tab);
    assert!(tab.lfs_states[1].showing_content);
    assert_eq!(tab.panes[1].buf.rope().to_string(), content_new);
    assert!(tab.panes[1].read_only);
    assert_eq!(fs::read_to_string(root.join("data.json")).unwrap(), ptr_new);

    // Swapping panes carries `lfs_states` along with `panes` and `sources`.
    tab.toggle_pane_lfs_content(&ctx, 0, false);
    wait_for_tab_load(&mut tab);
    assert!(!tab.lfs_states[0].showing_content);
    assert!(tab.lfs_states[1].showing_content);
    tab.swap_left_and_right_panes();
    assert!(tab.lfs_states[0].showing_content);
    assert!(!tab.lfs_states[1].showing_content);
    assert_eq!(tab.panes[0].buf.rope().to_string(), content_new);
    assert_eq!(tab.panes[1].buf.rope().to_string(), ptr_old);

    // Unchecking the swapped worktree pane restores pointer content and editability.
    tab.toggle_pane_lfs_content(&ctx, 0, false);
    wait_for_tab_load(&mut tab);
    assert!(!tab.lfs_states[0].showing_content);
    assert!(!tab.panes[0].read_only);
    assert_eq!(tab.panes[0].buf.rope().to_string(), ptr_new);

    // Dirty edits block LFS toggle; saving non-pointer text clears `lfs_states[0].info`.
    let full_len = tab.panes[0].buf.rope().len_chars();
    tab.panes[0].buf.replace_chars(
        0..full_len,
        "{\"plain\": true}\n",
        crate::text_buf::Pos::default(),
        None,
        crate::text_buf::EditGroup::Discrete,
    );
    assert!(tab.panes[0].buf.is_dirty());
    tab.toggle_pane_lfs_content(&ctx, 0, true);
    assert!(!tab.is_loading());
    assert!(!tab.lfs_states[0].requested_content);

    tab.focused_pane = 0;
    tab.save_focused();
    assert!(!tab.panes[0].buf.is_dirty());
    assert!(
        tab.lfs_states[0].info.is_none(),
        "saving regular text over an unsmudged pointer must clear LFS state"
    );

    // Missing local cache object shows a notice alongside the pointer, and Ctrl+R picks it up
    // once fetched into the local cache.
    let mut missing_tab = FileDiffTab::new(
        &ctx,
        9911,
        "missing & binary".into(),
        vec![
            PaneSpec {
                label: "HEAD:missing.txt".into(),
                path: None,
                save_path: None,
                source: PaneSource::GitBlob {
                    repo_root: root.to_path_buf(),
                    spec: OsString::from("HEAD:missing.txt"),
                    syntax_hint: root.join("missing.txt"),
                    missing_notice: "Missing".into(),
                    worktree_match: None,
                },
                reload_source: None,
            },
            PaneSpec {
                label: "HEAD:image.png".into(),
                path: None,
                save_path: None,
                source: PaneSource::GitBlob {
                    repo_root: root.to_path_buf(),
                    spec: OsString::from("HEAD:image.png"),
                    syntax_hint: root.join("image.png"),
                    missing_notice: "Missing".into(),
                    worktree_match: None,
                },
                reload_source: None,
            },
        ],
        &FileDiffSettings::default(),
        false,
        Vec::new(),
        &[],
        ThemeId::Dark,
    );
    wait_for_tab_load(&mut missing_tab);

    // Missing local cache object opens the fetch confirmation dialog and leaves the
    // checkbox unchecked until the user confirms or cancels.
    missing_tab.toggle_pane_lfs_content(&ctx, 0, true);
    wait_for_tab_load(&mut missing_tab);
    assert!(missing_tab.lfs_states[0].info.is_some());
    assert!(!missing_tab.lfs_states[0].showing_content);
    assert!(!missing_tab.lfs_states[0].requested_content);
    assert!(matches!(
        missing_tab.pending_modal,
        Some(FileDiffModal::FetchLfs { pane_idx: 0, .. })
    ));
    assert_eq!(missing_tab.panes[0].buf.rope().to_string(), ptr_missing);
    assert_eq!(missing_tab.panes[0].notice, None);

    // Dismissing the fetch dialog with Escape leaves the pointer cleanly displayed.
    let palette = Palette::dark();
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
        missing_tab.show_modal(ctx, &palette);
    });
    assert!(!missing_tab.has_modal_open());
    assert!(!missing_tab.lfs_states[0].showing_content);
    assert_eq!(missing_tab.panes[0].notice, None);

    // If a pane was already showing LFS content and its cache disappears before Ctrl+R,
    // reload falls back to a warning banner (without popping a surprise modal), and a
    // subsequent Ctrl+R once cached loads the actual content.
    missing_tab.lfs_states[0].showing_content = true;
    missing_tab.lfs_states[0].requested_content = true;
    missing_tab.reload_files(&ctx);
    wait_for_tab_load(&mut missing_tab);
    assert!(!missing_tab.has_modal_open());
    assert!(missing_tab.lfs_states[0].showing_content);
    assert!(!missing_tab.lfs_states[0].content_loaded);
    assert!(missing_tab.panes[0]
        .notice
        .as_deref()
        .is_some_and(|n| n.contains("not in local cache") && n.contains("git lfs fetch")));

    write_lfs_cache_object(root, oid_missing, content_missing.as_bytes());
    missing_tab.reload_files(&ctx);
    wait_for_tab_load(&mut missing_tab);
    assert!(missing_tab.lfs_states[0].showing_content);
    assert!(missing_tab.lfs_states[0].content_loaded);
    assert_eq!(missing_tab.panes[0].buf.rope().to_string(), content_missing);
    assert_eq!(missing_tab.panes[0].notice, None);

    // Binary cached LFS object triggers binary notice while keeping checkbox toggleable back.
    missing_tab.toggle_pane_lfs_content(&ctx, 1, true);
    wait_for_tab_load(&mut missing_tab);
    assert!(missing_tab.lfs_states[1].info.is_some());
    assert!(missing_tab.lfs_states[1].showing_content);
    assert!(missing_tab.panes[1].buf.rope().to_string().is_empty());
    assert!(missing_tab.panes[1]
        .notice
        .as_deref()
        .is_some_and(|n| n.contains("Binary file")));

    missing_tab.toggle_pane_lfs_content(&ctx, 1, false);
    wait_for_tab_load(&mut missing_tab);
    assert!(!missing_tab.lfs_states[1].showing_content);
    assert_eq!(missing_tab.panes[1].buf.rope().to_string(), ptr_bin);
    assert_eq!(missing_tab.panes[1].notice, None);

    // A pointer file outside any Git repo must not be marked as an LFS file.
    let outside_dir = tempfile::tempdir().unwrap();
    let outside_file = outside_dir.path().join("pointer.txt");
    fs::write(&outside_file, &ptr_old).unwrap();
    let (rx, _cancel) = spawn_file_loader(
        ctx,
        vec![LoadJob {
            index: 0,
            source: PaneSource::File(outside_file),
            lfs_mode: LfsLoadMode::DetectOnly,
            is_reload: false,
            confirmed_discard: false,
        }],
    );
    let loaded = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(loaded[0].lfs_info.is_none());
}

#[test]
fn pane_header_lfs_checkbox_renders_only_for_lfs_panes_clicks_and_cancels_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    run_git_test(root, &["init", "-q"]);
    run_git_test(root, &["config", "user.name", "Test"]);
    run_git_test(root, &["config", "user.email", "test@example.com"]);

    let oid = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
    let actual = "hello from local lfs cache\n";
    let ptr = lfs_pointer_text(oid, actual.len());
    fs::write(root.join("item.txt"), &ptr).unwrap();
    run_git_test(root, &["add", "item.txt"]);
    run_git_test(root, &["commit", "-q", "-m", "init"]);
    fs::write(root.join("item.txt"), "smudged worktree content\n").unwrap();
    write_lfs_cache_object(root, oid, actual.as_bytes());

    let ctx = egui::Context::default();
    let mut prefs = FileDiffSettings::default();
    let mut appearance = TestAppearance::default();

    let mut tab = FileDiffTab::new(
        &ctx,
        9912,
        "HEAD <> item.txt".into(),
        vec![
            PaneSpec {
                label: "HEAD:item.txt".into(),
                path: None,
                save_path: None,
                source: PaneSource::GitBlob {
                    repo_root: root.to_path_buf(),
                    spec: OsString::from("HEAD:item.txt"),
                    syntax_hint: root.join("item.txt"),
                    missing_notice: "Missing".into(),
                    worktree_match: None,
                },
                reload_source: None,
            },
            PaneSpec {
                label: "item.txt".into(),
                path: Some(root.join("item.txt")),
                save_path: Some(root.join("item.txt")),
                source: PaneSource::File(root.join("item.txt")),
                reload_source: None,
            },
        ],
        &prefs,
        false,
        Vec::new(),
        &[],
        ThemeId::Dark,
    );
    wait_for_tab_load(&mut tab);
    assert!(tab.lfs_states[0].info.is_some());
    assert!(tab.lfs_states[1].info.is_none());

    // Verify non-LFS pane 1 renders no "LFS content" checkbox, while LFS pane 0 does and
    // responds to clicks.
    let find_label = |shapes: &[egui::epaint::ClippedShape], label: &str| -> Option<Pos2> {
        fn visit(shape: &egui::epaint::Shape, label: &str) -> Option<Pos2> {
            match shape {
                egui::epaint::Shape::Text(ts) if ts.galley.text() == label => {
                    Some(ts.galley.rect.translate(ts.pos.to_vec2()).center())
                }
                egui::epaint::Shape::Vec(list) => list.iter().find_map(|s| visit(s, label)),
                _ => None,
            }
        }
        shapes.iter().find_map(|cs| visit(&cs.shape, label))
    };
    let click_events = |pos: Pos2| {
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
    };

    let palette = Palette::dark();
    let area = Rect::from_min_size(Pos2::ZERO, vec2(600.0, 200.0));
    let full_non_lfs = ctx.run(
        egui::RawInput {
            screen_rect: Some(area),
            ..Default::default()
        },
        |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let _ = show_pane_header(
                    ui,
                    tab.id,
                    1,
                    &tab.panes[1],
                    &tab.lfs_states[1],
                    false,
                    false,
                    false,
                    true,
                    false,
                    None,
                    area,
                    &palette,
                );
            });
        },
    );
    assert!(
        find_label(&full_non_lfs.shapes, "LFS content").is_none(),
        "non-LFS pane header must not render 'LFS content' checkbox"
    );

    let full = ctx.run(
        egui::RawInput {
            screen_rect: Some(area),
            ..Default::default()
        },
        |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let _ = show_pane_header(
                    ui,
                    tab.id,
                    0,
                    &tab.panes[0],
                    &tab.lfs_states[0],
                    false,
                    false,
                    true,
                    true,
                    false,
                    None,
                    area,
                    &palette,
                );
            });
        },
    );
    let click_pos = find_label(&full.shapes, "LFS content")
        .expect("LFS pane header must render 'LFS content' checkbox");

    // Clicking the checkbox in pane 0's header returns `toggled_lfs == Some(true)`.
    let mut toggled = None;
    let _ = ctx.run(
        egui::RawInput {
            screen_rect: Some(area),
            events: click_events(click_pos),
            ..Default::default()
        },
        |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let out = show_pane_header(
                    ui,
                    tab.id,
                    0,
                    &tab.panes[0],
                    &tab.lfs_states[0],
                    false,
                    false,
                    true,
                    true,
                    false,
                    None,
                    area,
                    &palette,
                );
                toggled = out.toggled_lfs;
            });
        },
    );
    assert_eq!(toggled, Some(true));

    // Cancelling an in-flight LFS load reverts `requested_content` back to `showing_content`.
    let (_tx, rx) = mpsc::channel();
    tab.panes[0].loading = true;
    tab.lfs_states[0].requested_content = true;
    tab.loader_rx = Some(rx);
    tab.stop_current_action();
    assert!(!tab.panes[0].loading);
    assert!(!tab.lfs_states[0].requested_content);
    assert!(!tab.lfs_states[0].showing_content);

    // Running a full `FileDiffTab::show` frame and clicking the rendered checkbox toggles
    // LFS content end-to-end.
    let ext = ExternalEditorConfig {
        use_default_system_editor: true,
        command: String::new(),
    };
    let tab_rect = Rect::from_min_size(Pos2::ZERO, vec2(1200.0, 500.0));
    let tab_out = ctx.run(
        egui::RawInput {
            screen_rect: Some(tab_rect),
            ..Default::default()
        },
        |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let mut diff_appearance = appearance.borrow();
                tab.show(
                    ui,
                    &mut prefs,
                    &mut diff_appearance,
                    &palette,
                    0,
                    EditorViewOptions::default(),
                    &ext,
                    true,
                );
            });
        },
    );
    let live_click = find_label(&tab_out.shapes, "LFS content")
        .expect("FileDiffTab::show should render 'LFS content' checkbox on LFS pane");
    let _ = ctx.run(
        egui::RawInput {
            screen_rect: Some(tab_rect),
            events: click_events(live_click),
            ..Default::default()
        },
        |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let mut diff_appearance = appearance.borrow();
                tab.show(
                    ui,
                    &mut prefs,
                    &mut diff_appearance,
                    &palette,
                    0,
                    EditorViewOptions::default(),
                    &ext,
                    true,
                );
            });
        },
    );
    wait_for_tab_load(&mut tab);
    assert!(tab.lfs_states[0].showing_content);
    assert!(tab.lfs_states[0].content_loaded);
    assert_eq!(tab.panes[0].buf.rope().to_string(), actual);
    assert_eq!(tab.panes[1].buf.rope().to_string(), "smudged worktree content\n");

    // Narrow pane header switches the LFS checkbox label to compact "LFS".
    let narrow = Rect::from_min_size(Pos2::ZERO, vec2(320.0, 200.0));
    let narrow_out = ctx.run(
        egui::RawInput {
            screen_rect: Some(narrow),
            ..Default::default()
        },
        |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let _ = show_pane_header(
                    ui,
                    tab.id,
                    0,
                    &tab.panes[0],
                    &tab.lfs_states[0],
                    false,
                    false,
                    true,
                    true,
                    false,
                    None,
                    narrow,
                    &palette,
                );
            });
        },
    );
    assert!(
        find_label(&narrow_out.shapes, "LFS").is_some(),
        "narrow pane header should use compact 'LFS' checkbox label"
    );
    assert!(
        find_label(&narrow_out.shapes, "LFS content").is_none(),
        "narrow pane header should not render wide 'LFS content' label"
    );
}

#[test]
fn lfs_edge_cases_worktree_match_output_save_size_mismatch_invalid_utf8_and_overlapping_load() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    run_git_test(root, &["init", "-q"]);
    run_git_test(root, &["config", "user.name", "Test"]);
    run_git_test(root, &["config", "user.email", "test@example.com"]);

    let oid_mismatch = "1010101010101010101010101010101010101010101010101010101010101010";
    let oid_bin_mismatch = "2020202020202020202020202020202020202020202020202020202020202020";
    let oid_bad_utf8 = "3030303030303030303030303030303030303030303030303030303030303030";
    let oid_wt = "4040404040404040404040404040404040404040404040404040404040404040";
    let oid_missing = "5050505050505050505050505050505050505050505050505050505050505050";

    // Rounded-equal mismatch: 1025 bytes on disk vs 1026 bytes declared in pointer (both "1.0 KiB").
    let mismatch_bytes = "a".repeat(1025);
    let ptr_mismatch = lfs_pointer_text(oid_mismatch, 1026);
    // Binary cached object with mismatched size preserves BOTH binary and size-mismatch notices.
    let bin_bytes: &[u8] = b"\x00\x01\x02\x03";
    let ptr_bin_mismatch = lfs_pointer_text(oid_bin_mismatch, 999);
    // Invalid UTF-8 cached object decodes lossily and stays read-only with a notice.
    let invalid_utf8_bytes: &[u8] = b"hello \xff world\n";
    let ptr_bad_utf8 = lfs_pointer_text(oid_bad_utf8, invalid_utf8_bytes.len());
    let wt_actual = "actual worktree lfs content\n";
    let ptr_wt = lfs_pointer_text(oid_wt, wt_actual.len());
    let ptr_missing = lfs_pointer_text(oid_missing, 42);

    fs::write(root.join("mismatch.txt"), &ptr_mismatch).unwrap();
    fs::write(root.join("bin_mismatch.dat"), &ptr_bin_mismatch).unwrap();
    fs::write(root.join("bad_utf8.txt"), &ptr_bad_utf8).unwrap();
    fs::write(root.join("wt_blob.txt"), &ptr_wt).unwrap();
    fs::write(root.join("missing.txt"), &ptr_missing).unwrap();
    run_git_test(root, &["add", "."]);
    run_git_test(root, &["commit", "-q", "-m", "lfs edge cases"]);

    write_lfs_cache_object(root, oid_mismatch, mismatch_bytes.as_bytes());
    write_lfs_cache_object(root, oid_bin_mismatch, bin_bytes);
    write_lfs_cache_object(root, oid_bad_utf8, invalid_utf8_bytes);
    write_lfs_cache_object(root, oid_wt, wt_actual.as_bytes());

    let ctx = egui::Context::default();

    // 1. Size-mismatch prints exact byte counts; binary+mismatch combines both notices;
    //    invalid UTF-8 decodes lossily; missing object sets `content_loaded == false`.
    let (rx, _cancel) = spawn_file_loader(
        ctx.clone(),
        vec![
            LoadJob {
                index: 0,
                source: PaneSource::File(root.join("mismatch.txt")),
                lfs_mode: LfsLoadMode::ResolveCache,
                is_reload: false,
                confirmed_discard: false,
            },
            LoadJob {
                index: 1,
                source: PaneSource::File(root.join("bin_mismatch.dat")),
                lfs_mode: LfsLoadMode::ResolveCache,
                is_reload: false,
                confirmed_discard: false,
            },
            LoadJob {
                index: 2,
                source: PaneSource::File(root.join("bad_utf8.txt")),
                lfs_mode: LfsLoadMode::ResolveCache,
                is_reload: false,
                confirmed_discard: false,
            },
            LoadJob {
                index: 3,
                source: PaneSource::File(root.join("missing.txt")),
                lfs_mode: LfsLoadMode::ResolveCache,
                is_reload: false,
                confirmed_discard: false,
            },
        ],
    );
    let mut loaded = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    loaded.sort_by_key(|item| item.index);

    let m0 = loaded[0].outcome.as_ref().unwrap();
    assert!(loaded[0].lfs_content_loaded);
    assert!(m0
        .notice
        .as_deref()
        .is_some_and(|n| n.contains("1025 bytes") && n.contains("1026 bytes")));

    let m1 = loaded[1].outcome.as_ref().unwrap();
    assert!(loaded[1].lfs_content_loaded);
    assert!(m1
        .notice
        .as_deref()
        .is_some_and(|n| n.contains("Binary file") && n.contains("4 B") && n.contains("999 B")));

    let m2 = loaded[2].outcome.as_ref().unwrap();
    assert!(loaded[2].lfs_content_loaded);
    assert!(m2.read_only);
    assert!(m2.buffer.rope().to_string().contains('\u{FFFD}'));
    assert!(m2
        .notice
        .as_deref()
        .is_some_and(|n| n.contains("Invalid UTF-8")));

    let m3 = loaded[3].outcome.as_ref().unwrap();
    assert!(loaded[3].resolved_lfs);
    assert!(!loaded[3].lfs_content_loaded);
    assert_eq!(m3.buffer.rope().to_string(), ptr_missing);

    // 2. GitBlob with `worktree_match`: when right pane starts unbound (worktree is smudged),
    //    checking LFS content and later reloading after replacing the blob with non-LFS text
    //    must rebind to the matching working-tree file instead of staying read-only.
    fs::write(root.join("wt_blob.txt"), wt_actual).unwrap();
    let mut wt_tab = FileDiffTab::new(
        &ctx,
        9920,
        "wt_blob.txt".into(),
        vec![
            PaneSpec {
                label: "HEAD:mismatch.txt".into(),
                path: None,
                save_path: None,
                source: PaneSource::GitBlob {
                    repo_root: root.to_path_buf(),
                    spec: OsString::from("HEAD:mismatch.txt"),
                    syntax_hint: root.join("mismatch.txt"),
                    missing_notice: "Missing".into(),
                    worktree_match: None,
                },
                reload_source: None,
            },
            PaneSpec {
                label: "INDEX:wt_blob.txt".into(),
                path: None,
                save_path: None,
                source: PaneSource::GitBlob {
                    repo_root: root.to_path_buf(),
                    spec: OsString::from(":wt_blob.txt"),
                    syntax_hint: root.join("wt_blob.txt"),
                    missing_notice: "Missing".into(),
                    worktree_match: Some(root.join("wt_blob.txt")),
                },
                reload_source: None,
            },
        ],
        &FileDiffSettings::default(),
        false,
        Vec::new(),
        &[],
        ThemeId::Dark,
    );
    wait_for_tab_load(&mut wt_tab);
    assert!(wt_tab.panes[1].read_only, "pointer blob != smudged worktree");
    assert!(wt_tab.lfs_states[1].info.is_some());

    wt_tab.toggle_pane_lfs_content(&ctx, 1, true);
    wait_for_tab_load(&mut wt_tab);
    assert!(wt_tab.lfs_states[1].showing_content);
    assert!(wt_tab.lfs_states[1].content_loaded);
    assert_eq!(wt_tab.panes[1].buf.rope().to_string(), wt_actual);

    // Stage the plain non-LFS file so `:wt_blob.txt` now matches worktree and is no longer LFS.
    run_git_test(root, &["add", "wt_blob.txt"]);
    wt_tab.reload_files(&ctx);
    wait_for_tab_load(&mut wt_tab);
    assert!(wt_tab.lfs_states[1].info.is_none());
    assert!(!wt_tab.lfs_states[1].showing_content);
    assert!(!wt_tab.panes[1].read_only, "non-LFS blob matching worktree must bind editable");
    assert_eq!(wt_tab.panes[1].label, "INDEX:wt_blob.txt (Worktree)");

    // 3. Overlapping load: toggling pane 1 while pane 0 is already loading with `requested_content`
    //    preserves pane 0's LFS resolution job in the combined batch.
    let mut overlap_tab = FileDiffTab::new(
        &ctx,
        9921,
        "overlap".into(),
        vec![
            PaneSpec {
                label: "HEAD:mismatch.txt".into(),
                path: None,
                save_path: None,
                source: PaneSource::GitBlob {
                    repo_root: root.to_path_buf(),
                    spec: OsString::from("HEAD:mismatch.txt"),
                    syntax_hint: root.join("mismatch.txt"),
                    missing_notice: "Missing".into(),
                    worktree_match: None,
                },
                reload_source: None,
            },
            PaneSpec {
                label: "HEAD:bad_utf8.txt".into(),
                path: None,
                save_path: None,
                source: PaneSource::GitBlob {
                    repo_root: root.to_path_buf(),
                    spec: OsString::from("HEAD:bad_utf8.txt"),
                    syntax_hint: root.join("bad_utf8.txt"),
                    missing_notice: "Missing".into(),
                    worktree_match: None,
                },
                reload_source: None,
            },
        ],
        &FileDiffSettings::default(),
        false,
        Vec::new(),
        &[],
        ThemeId::Dark,
    );
    wait_for_tab_load(&mut overlap_tab);
    let (_hold_tx, hold_rx) = mpsc::channel();
    overlap_tab.panes[0].loading = true;
    overlap_tab.lfs_states[0].requested_content = true;
    overlap_tab.loader_rx = Some(hold_rx);
    overlap_tab.toggle_pane_lfs_content(&ctx, 1, true);
    wait_for_tab_load(&mut overlap_tab);
    assert!(overlap_tab.lfs_states[0].showing_content);
    assert!(overlap_tab.lfs_states[0].content_loaded);
    assert!(overlap_tab.lfs_states[1].showing_content);
    assert!(overlap_tab.lfs_states[1].content_loaded);

    // 4. Separate `--output` save target clears stale LFS state on save and keeps LFS disabled
    //    on conflict reload; Save As outside a Git repo clears LFS state as well.
    let output_target = root.join("merged_out.txt");
    let mut out_tab = FileDiffTab::new(
        &ctx,
        9922,
        "output-lfs".into(),
        vec![
            PaneSpec {
                label: "mismatch.txt".into(),
                path: Some(root.join("mismatch.txt")),
                save_path: Some(output_target.clone()),
                source: PaneSource::File(root.join("mismatch.txt")),
                reload_source: None,
            },
            PaneSpec {
                label: "bad_utf8.txt".into(),
                path: Some(root.join("bad_utf8.txt")),
                save_path: Some(root.join("bad_utf8.txt")),
                source: PaneSource::File(root.join("bad_utf8.txt")),
                reload_source: None,
            },
        ],
        &FileDiffSettings::default(),
        false,
        Vec::new(),
        &[],
        ThemeId::Dark,
    );
    wait_for_tab_load(&mut out_tab);
    assert!(out_tab.lfs_states[0].info.is_some());
    assert!(out_tab.lfs_states[1].info.is_some());

    // Editing pane 0 and saving to `--output` clears pane 0's stale LFS state.
    out_tab.panes[0].buf.replace_chars(
        0..7,
        "merged!",
        crate::text_buf::Pos::default(),
        None,
        crate::text_buf::EditGroup::Discrete,
    );
    out_tab.focused_pane = 0;
    out_tab.save_focused();
    assert!(!out_tab.panes[0].buf.is_dirty());
    assert!(
        out_tab.lfs_states[0].info.is_none(),
        "saving to a separate --output path must clear stale LFS state for the input source"
    );

    // Conflict reload of `--output` containing an LFS pointer keeps LFS disabled because
    // `sources[0]` still points to the input file rather than `output_target`.
    fs::write(&output_target, &ptr_wt).unwrap();
    out_tab.reload_conflict_panes(&ctx, &[0]);
    wait_for_tab_load(&mut out_tab);
    assert_eq!(out_tab.panes[0].buf.rope().to_string(), ptr_wt);
    assert!(out_tab.lfs_states[0].info.is_none());

    // Save As of an unsmudged pointer pane to a path outside any Git repo clears LFS state.
    let outside_dir = tempfile::tempdir().unwrap();
    let outside_saved = outside_dir.path().join("exported_pointer.txt");
    out_tab.apply_save_as(1, outside_saved);
    assert!(
        out_tab.lfs_states[1].info.is_none(),
        "Save As outside a Git repo must clear LFS state"
    );
}

fn find_rendered_label(shapes: &[egui::epaint::ClippedShape], label: &str) -> Option<Pos2> {
    fn visit(shape: &egui::epaint::Shape, label: &str) -> Option<Pos2> {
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

fn primary_click_events(pos: Pos2) -> Vec<egui::Event> {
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

fn render_diff_modal(
    ctx: &egui::Context,
    tab: &mut FileDiffTab,
    palette: &Palette,
    rect: Rect,
) -> egui::FullOutput {
    let mut out = egui::FullOutput::default();
    // Run two frames so a newly opened `egui::Window` completes its sizing pass.
    for _ in 0..2 {
        out = ctx.run(
            egui::RawInput {
                screen_rect: Some(rect),
                ..Default::default()
            },
            |ctx| {
                tab.show_modal(ctx, palette);
            },
        );
    }
    out
}

fn make_git_head_vs_worktree_tab(
    ctx: &egui::Context,
    id_seed: u64,
    repo_root: &Path,
    rel_name: &str,
) -> FileDiffTab {
    let mut tab = FileDiffTab::new(
        ctx,
        id_seed,
        format!("HEAD <> {rel_name}"),
        vec![
            PaneSpec {
                label: format!("HEAD:{rel_name}"),
                path: None,
                save_path: None,
                source: PaneSource::GitBlob {
                    repo_root: repo_root.to_path_buf(),
                    spec: OsString::from(format!("HEAD:{rel_name}")),
                    syntax_hint: repo_root.join(rel_name),
                    missing_notice: "Missing".into(),
                    worktree_match: None,
                },
                reload_source: None,
            },
            PaneSpec {
                label: rel_name.into(),
                path: Some(repo_root.join(rel_name)),
                save_path: Some(repo_root.join(rel_name)),
                source: PaneSource::File(repo_root.join(rel_name)),
                reload_source: None,
            },
        ],
        &FileDiffSettings::default(),
        false,
        Vec::new(),
        &[],
        ThemeId::Dark,
    );
    wait_for_tab_load(&mut tab);
    tab
}

#[test]
fn lfs_fetch_modal_cancel_error_toctou_reload_and_cancel_in_flight() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    run_git_test(root, &["init", "-q"]);
    run_git_test(root, &["config", "user.name", "Test"]);
    run_git_test(root, &["config", "user.email", "test@example.com"]);

    let oid = "9999999999999999999999999999999999999999999999999999999999999999";
    let other_oid = "8888888888888888888888888888888888888888888888888888888888888888";
    let ptr = lfs_pointer_text(oid, 128);
    let other_ptr = lfs_pointer_text(other_oid, 9_999_999);
    fs::write(root.join("uncached.txt"), &ptr).unwrap();
    run_git_test(root, &["add", "uncached.txt"]);
    run_git_test(root, &["commit", "-q", "-m", "init"]);

    let ctx = egui::Context::default();
    let palette = Palette::dark();
    let modal_rect = Rect::from_min_size(Pos2::ZERO, vec2(800.0, 500.0));
    let mut tab = make_git_head_vs_worktree_tab(&ctx, 9930, root, "uncached.txt");
    assert!(!tab.panes[1].read_only);

    // Checking LFS content on pane 1 opens FetchLfs without losing editability or jumping scroll.
    tab.pending_jump_first = false;
    tab.toggle_pane_lfs_content(&ctx, 1, true);
    wait_for_tab_load(&mut tab);
    assert!(!tab.pending_jump_first, "prompt-only load must not jump scroll position");
    assert!(matches!(
        tab.pending_modal,
        Some(FileDiffModal::FetchLfs { pane_idx: 1, .. })
    ));
    assert!(!tab.panes[1].read_only);

    // Render modal and click Cancel button.
    let modal_out = render_diff_modal(&ctx, &mut tab, &palette, modal_rect);
    assert!(find_rendered_label(&modal_out.shapes, "Fetch").is_some());
    let cancel_pos = find_rendered_label(&modal_out.shapes, "Cancel")
        .expect("FetchLfs modal should render Cancel button");
    let _ = ctx.run(
        egui::RawInput {
            screen_rect: Some(modal_rect),
            events: primary_click_events(cancel_pos),
            ..Default::default()
        },
        |ctx| {
            tab.show_modal(ctx, &palette);
        },
    );
    assert!(!tab.has_modal_open());
    assert!(!tab.is_loading());
    assert!(!tab.lfs_states[1].showing_content);
    assert!(!tab.panes[1].read_only);

    // TOCTOU guard: if the file changes to a different OID while the modal is open, clicking
    // Fetch refuses to download the unconfirmed object and alerts the user.
    tab.toggle_pane_lfs_content(&ctx, 1, true);
    wait_for_tab_load(&mut tab);
    assert!(tab.has_modal_open());
    fs::write(root.join("uncached.txt"), &other_ptr).unwrap();
    let modal_toctou = render_diff_modal(&ctx, &mut tab, &palette, modal_rect);
    let fetch_toctou_pos = find_rendered_label(&modal_toctou.shapes, "Fetch")
        .expect("FetchLfs modal should render Fetch button");
    let _ = ctx.run(
        egui::RawInput {
            screen_rect: Some(modal_rect),
            events: primary_click_events(fetch_toctou_pos),
            ..Default::default()
        },
        |ctx| {
            tab.show_modal(ctx, &palette);
        },
    );
    wait_for_tab_load(&mut tab);
    assert!(!tab.lfs_states[1].showing_content);
    assert!(tab.panes[1]
        .notice
        .as_deref()
        .is_some_and(|n| n.contains("LFS pointer changed before fetch")));

    // Restore original pointer, re-open modal, and click Fetch on remote-less repo:
    // fails cleanly without double periods, reverts checkbox, and keeps worktree editable.
    fs::write(root.join("uncached.txt"), &ptr).unwrap();
    tab.reload_files(&ctx);
    wait_for_tab_load(&mut tab);
    tab.toggle_pane_lfs_content(&ctx, 1, true);
    wait_for_tab_load(&mut tab);
    let modal_out2 = render_diff_modal(&ctx, &mut tab, &palette, modal_rect);
    let fetch_pos = find_rendered_label(&modal_out2.shapes, "Fetch")
        .expect("FetchLfs modal should render Fetch button");
    let _ = ctx.run(
        egui::RawInput {
            screen_rect: Some(modal_rect),
            events: primary_click_events(fetch_pos),
            ..Default::default()
        },
        |ctx| {
            tab.show_modal(ctx, &palette);
        },
    );
    assert!(!tab.has_modal_open());
    assert!(tab.is_loading());
    assert!(tab.loader_fetching_lfs);
    // While a fetch is in flight, toggling LFS on another pane is ignored.
    tab.toggle_pane_lfs_content(&ctx, 0, true);
    assert!(!tab.lfs_states[0].requested_content);

    wait_for_tab_load(&mut tab);
    assert!(!tab.loader_fetching_lfs);
    assert!(!tab.lfs_states[1].showing_content);
    assert!(!tab.lfs_states[1].requested_content);
    assert!(!tab.panes[1].read_only);
    assert_eq!(tab.panes[1].buf.rope().to_string(), ptr);
    let fail_notice = tab.panes[1].notice.as_deref().unwrap_or("");
    assert!(fail_notice.contains("Failed to fetch LFS object"));
    assert!(!fail_notice.contains(".. Showing"), "avoid double periods: {fail_notice}");

    // Ctrl+R (`reload_files`) while an LFS fetch is in flight cancels the token, clears
    // `loader_fetching_lfs`, and resets `requested_content` immediately.
    let (_hold_tx0, hold_rx0) = mpsc::channel();
    let reload_cancel = Arc::new(LfsCancelToken::new());
    tab.panes[0].loading = true;
    tab.lfs_states[0].requested_content = true;
    tab.loader_rx = Some(hold_rx0);
    tab.loader_cancel = Some(Arc::clone(&reload_cancel));
    tab.loader_fetching_lfs = true;
    tab.reload_files(&ctx);
    assert!(reload_cancel.is_cancelled());
    assert!(!tab.loader_fetching_lfs);
    assert!(!tab.lfs_states[0].requested_content);
    wait_for_tab_load(&mut tab);

    // Clicking the toolbar "Cancel" button while fetching LFS cancels the fetch directly
    // even when the Find bar is open.
    let (_hold_tx_btn, hold_rx_btn) = mpsc::channel();
    let btn_cancel_flag = Arc::new(LfsCancelToken::new());
    tab.find_open = true;
    tab.panes[0].loading = true;
    tab.lfs_states[0].requested_content = true;
    tab.loader_rx = Some(hold_rx_btn);
    tab.loader_cancel = Some(Arc::clone(&btn_cancel_flag));
    tab.loader_fetching_lfs = true;
    let mut prefs = FileDiffSettings::default();
    let mut appearance = TestAppearance::default();
    let ext = ExternalEditorConfig {
        use_default_system_editor: true,
        command: String::new(),
    };
    let tab_rect = Rect::from_min_size(Pos2::ZERO, vec2(1200.0, 500.0));
    let bar_out = ctx.run(
        egui::RawInput {
            screen_rect: Some(tab_rect),
            ..Default::default()
        },
        |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let mut diff_appearance = appearance.borrow();
                tab.show(
                    ui,
                    &mut prefs,
                    &mut diff_appearance,
                    &palette,
                    0,
                    EditorViewOptions::default(),
                    &ext,
                    true,
                );
            });
        },
    );
    let cancel_btn_pos = find_rendered_label(&bar_out.shapes, "Cancel")
        .expect("toolbar should show clickable Cancel button while fetching LFS");
    let _ = ctx.run(
        egui::RawInput {
            screen_rect: Some(tab_rect),
            events: primary_click_events(cancel_btn_pos),
            ..Default::default()
        },
        |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let mut diff_appearance = appearance.borrow();
                tab.show(
                    ui,
                    &mut prefs,
                    &mut diff_appearance,
                    &palette,
                    0,
                    EditorViewOptions::default(),
                    &ext,
                    true,
                );
            });
        },
    );
    assert!(btn_cancel_flag.is_cancelled());
    assert!(!tab.loader_fetching_lfs);
    assert!(tab.find_open, "toolbar Cancel button must cancel fetch without closing Find bar");
    assert_eq!(tab.status_message.as_deref(), Some("Cancelled Git LFS fetch."));
    tab.find_open = false;

    // Escape cancels an in-flight LFS fetch and signals `loader_cancel`.
    let (_hold_tx, hold_rx) = mpsc::channel();
    let cancel_flag = Arc::new(LfsCancelToken::new());
    tab.panes[0].loading = true;
    tab.lfs_states[0].requested_content = true;
    tab.loader_rx = Some(hold_rx);
    tab.loader_cancel = Some(Arc::clone(&cancel_flag));
    tab.loader_fetching_lfs = true;
    tab.stop_current_action();
    assert!(cancel_flag.is_cancelled());
    assert!(!tab.loader_fetching_lfs);
    assert!(!tab.lfs_states[0].requested_content);
    assert_eq!(tab.status_message.as_deref(), Some("Cancelled Git LFS fetch."));

    // Dropping the tab while a loader/fetch is active signals `loader_cancel`.
    let drop_cancel = Arc::new(LfsCancelToken::new());
    tab.loader_cancel = Some(Arc::clone(&drop_cancel));
    drop(tab);
    assert!(drop_cancel.is_cancelled());
}

#[test]
fn lfs_fetch_modal_end_to_end_with_local_remote() {
    let has_git_lfs = std::process::Command::new("git")
        .args(["lfs", "version"])
        .output()
        .is_ok_and(|o| o.status.success());
    if !has_git_lfs {
        return;
    }
    let work = tempfile::tempdir().unwrap();
    let remote = work.path().join("remote");
    let clone = work.path().join("clone");
    fs::create_dir_all(&remote).unwrap();
    run_git_test(&remote, &["init", "-q"]);
    run_git_test(&remote, &["config", "user.name", "Test"]);
    run_git_test(&remote, &["config", "user.email", "test@example.com"]);
    run_git_test(&remote, &["lfs", "install", "--local"]);
    run_git_test(&remote, &["lfs", "track", "*.json"]);
    let actual = "{\n  \"fetched\": true\n}\n";
    fs::write(remote.join("cfg.json"), actual).unwrap();
    run_git_test(&remote, &["add", ".gitattributes", "cfg.json"]);
    run_git_test(&remote, &["commit", "-q", "-m", "add lfs json"]);

    let clone_st = std::process::Command::new("git")
        .env("LC_ALL", "C")
        .env("GIT_LFS_SKIP_SMUDGE", "1")
        .args(["clone", "-q"])
        .arg(&remote)
        .arg(&clone)
        .status()
        .unwrap();
    assert!(clone_st.success());

    let ctx = egui::Context::default();
    let palette = Palette::dark();
    let modal_rect = Rect::from_min_size(Pos2::ZERO, vec2(800.0, 500.0));
    let mut remote_tab = make_git_head_vs_worktree_tab(&ctx, 9931, &clone, "cfg.json");
    assert!(remote_tab.lfs_states[0].info.is_some());
    assert!(!remote_tab.lfs_states[0].showing_content);

    // Toggle pane 0 ON -> opens FetchLfs -> click Fetch -> displays actual JSON read-only.
    remote_tab.toggle_pane_lfs_content(&ctx, 0, true);
    wait_for_tab_load(&mut remote_tab);
    assert!(matches!(
        remote_tab.pending_modal,
        Some(FileDiffModal::FetchLfs { pane_idx: 0, .. })
    ));
    let m_out = render_diff_modal(&ctx, &mut remote_tab, &palette, modal_rect);
    let btn_fetch = find_rendered_label(&m_out.shapes, "Fetch")
        .expect("FetchLfs modal should render Fetch button");
    let _ = ctx.run(
        egui::RawInput {
            screen_rect: Some(modal_rect),
            events: primary_click_events(btn_fetch),
            ..Default::default()
        },
        |ctx| {
            remote_tab.show_modal(ctx, &palette);
        },
    );
    wait_for_tab_load(&mut remote_tab);
    assert!(remote_tab.lfs_states[0].showing_content);
    assert!(remote_tab.lfs_states[0].content_loaded);
    assert!(remote_tab.panes[0].read_only);
    assert_eq!(remote_tab.panes[0].notice, None);
    assert_eq!(remote_tab.panes[0].buf.rope().to_string(), actual);
    assert_eq!(remote_tab.panes[0].syntax.syntax_name(), "JSON");

    // Pane 1 now finds the same object in local cache immediately without a modal.
    remote_tab.toggle_pane_lfs_content(&ctx, 1, true);
    wait_for_tab_load(&mut remote_tab);
    assert!(!remote_tab.has_modal_open());
    assert!(remote_tab.lfs_states[1].showing_content);
    assert!(remote_tab.lfs_states[1].content_loaded);
    assert!(remote_tab.panes[1].read_only);
    assert_eq!(remote_tab.panes[1].buf.rope().to_string(), actual);
}

#[test]
fn parse_goto_line_spec_cases() {
    assert_eq!(parse_goto_line_spec("1"), Some((0, None)));
    assert_eq!(parse_goto_line_spec(" 42 "), Some((41, None)));
    assert_eq!(parse_goto_line_spec("42:10"), Some((41, Some(9))));
    assert_eq!(parse_goto_line_spec(" 42 : 10 "), Some((41, Some(9))));
    assert_eq!(parse_goto_line_spec("999999"), Some((999998, None)));

    for invalid in [
        "", "   ", "0", "+1", "42:+5", "42:0", "0:1", "-5", "abc", "42:", ":5", "42:10:1",
    ] {
        assert_eq!(parse_goto_line_spec(invalid), None, "expected None for {invalid:?}");
    }
}

#[test]
fn ctrl_g_opens_goto_line_bar_jumps_clamps_and_closes() {
    let mut prefs = FileDiffSettings::default();
    let long_tail = "x".repeat(260);
    let left = (1..=50)
        .map(|i| format!("left line {i:02} {long_tail}"))
        .collect::<Vec<_>>()
        .join("\n");
    let right = (1..=50)
        .map(|i| format!("right line {i:02} {long_tail}"))
        .collect::<Vec<_>>()
        .join("\n");
    let ctx = egui::Context::default();
    let mut tab = make_two_way_tab(&ctx, &left, &right);
    tab.focused_pane = 0;
    let palette = Palette::dark();
    let opts = EditorViewOptions::default();
    let ext = ExternalEditorConfig {
        use_default_system_editor: true,
        command: String::new(),
    };

    let send_events = |ctx: &egui::Context,
                       tab: &mut FileDiffTab,
                       prefs: &mut FileDiffSettings,
                       events: Vec<egui::Event>| {
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(800.0, 300.0))),
            events,
            ..Default::default()
        };
        let mut appearance = TestAppearance::default();
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let mut diff_appearance = appearance.borrow();
                tab.show(ui, prefs, &mut diff_appearance, &palette, 0, opts, &ext, true);
            });
        });
    };
    let key_evt = |mods: Modifiers, key: Key| egui::Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: mods,
    };

    // Shift+Ctrl+G no longer triggers Find Next/Prev or opens Find.
    send_events(
        &ctx,
        &mut tab,
        &mut prefs,
        vec![key_evt(Modifiers::COMMAND.plus(Modifiers::SHIFT), Key::G)],
    );
    assert!(!tab.find_open);
    assert!(!tab.goto_open);

    // Ctrl+G opens Go to Line bar without opening Find bar.
    send_events(&ctx, &mut tab, &mut prefs, vec![key_evt(Modifiers::COMMAND, Key::G)]);
    assert!(tab.goto_open);
    assert!(!tab.find_open);
    assert!(!tab.goto_invalid);

    // Render one frame so goto_input receives focus, then submit invalid input via Enter.
    send_events(&ctx, &mut tab, &mut prefs, vec![]);
    assert!(tab.goto_input_focused);
    tab.goto_input = "0".into();
    send_events(&ctx, &mut tab, &mut prefs, vec![key_evt(Modifiers::NONE, Key::Enter)]);
    assert!(tab.goto_open);
    assert!(tab.goto_invalid);
    assert_eq!(tab.panes[0].cursor.line, 0);

    // Submit valid line:col on a long line via Enter -> jumps vertically & horizontally,
    // closes bar, restores editor focus, and syncs sibling pane when lock_scroll is on.
    send_events(&ctx, &mut tab, &mut prefs, vec![]);
    tab.goto_input = "35:220".into();
    send_events(&ctx, &mut tab, &mut prefs, vec![key_evt(Modifiers::NONE, Key::Enter)]);
    assert!(!tab.goto_open);
    assert!(!tab.goto_invalid);
    assert_eq!(tab.panes[0].cursor.line, 34);
    assert_eq!(tab.panes[0].cursor.col, 219);
    assert!(tab.panes[0].scroll_y > 0.0);
    assert!(tab.panes[0].scroll_x > 0.0);
    assert!(tab.panes[1].scroll_y > 0.0);
    assert!(tab.panes[1].scroll_x > 0.0);

    // Out-of-range line clamps to the last line safely.
    tab.open_goto_line_bar();
    tab.goto_input = "9999".into();
    assert!(tab.run_goto_line());
    assert_eq!(tab.panes[0].cursor.line, 49);
    assert_eq!(tab.panes[0].cursor.col, 0);

    // Re-opening Ctrl+G clears previous input.
    tab.goto_input = "12".into();
    tab.open_goto_line_bar();
    assert!(tab.goto_input.is_empty());

    // Escape in UI closes Go to Line first while keeping Find open, then closes Find.
    tab.find_open = true;
    send_events(&ctx, &mut tab, &mut prefs, vec![key_evt(Modifiers::NONE, Key::Escape)]);
    assert!(!tab.goto_open);
    assert!(tab.find_open);
    send_events(&ctx, &mut tab, &mut prefs, vec![key_evt(Modifiers::NONE, Key::Escape)]);
    assert!(!tab.find_open);
}

#[test]
fn diff_view_alt_e_opens_external_editor_without_inserting_text() {
    let dir = tempfile::tempdir().unwrap();
    let left_path = dir.path().join("left.txt");
    let right_path = dir.path().join("right.txt");
    std::fs::write(&left_path, "hello world\n").unwrap();
    std::fs::write(&right_path, "hello world\n").unwrap();

    let ctx = egui::Context::default();
    let mut prefs = FileDiffSettings::default();
    let mut tab = FileDiffTab::new(
        &ctx,
        101,
        "alt-e".into(),
        vec![
            PaneSpec {
                label: "left".into(),
                path: Some(left_path.clone()),
                save_path: Some(left_path.clone()),
                source: PaneSource::File(left_path),
                reload_source: None,
            },
            PaneSpec {
                label: "right".into(),
                path: Some(right_path.clone()),
                save_path: Some(right_path.clone()),
                source: PaneSource::File(right_path),
                reload_source: None,
            },
        ],
        &prefs,
        false,
        Vec::new(),
        &[],
        ThemeId::Dark,
    );
    wait_for_tab_load(&mut tab);
    let palette = Palette::for_theme(ThemeId::Dark);
    let ext_cfg = ExternalEditorConfig {
        use_default_system_editor: false,
        command: if cfg!(windows) {
            "cmd /c exit 0".into()
        } else {
            "/usr/bin/env true".into()
        },
    };
    let run_with_events = |tab: &mut FileDiffTab,
                           prefs: &mut FileDiffSettings,
                           events: Vec<egui::Event>| {
        let mut appearance = TestAppearance::default();
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1000.0, 600.0))),
                events,
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let mut diff_appearance = appearance.borrow();
                    tab.show(
                        ui,
                        prefs,
                        &mut diff_appearance,
                        &palette,
                        0,
                        EditorViewOptions::default(),
                        &ext_cfg,
                        true,
                    );
                });
            },
        );
    };

    // Focus pane cleanly.
    run_with_events(&mut tab, &mut prefs, vec![]);
    run_with_events(&mut tab, &mut prefs, vec![]);

    // Shift+Ctrl+O is no longer bound to OpenExternal in FileDiffTab.
    tab.status_message = None;
    run_with_events(
        &mut tab,
        &mut prefs,
        vec![egui::Event::Key {
            key: Key::O,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::COMMAND.plus(Modifiers::SHIFT),
        }],
    );
    assert!(tab.status_message.is_none());

    // Alt+E (even with a companion Text("e")) opens the external editor without mutating text.
    run_with_events(
        &mut tab,
        &mut prefs,
        vec![
            egui::Event::Key {
                key: Key::E,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::ALT,
            },
            egui::Event::Text("e".into()),
        ],
    );
    assert!(
        tab.status_message
            .as_deref()
            .is_some_and(|s| s.contains("Opened") && s.contains("external editor")),
        "expected external editor status, got {:?}",
        tab.status_message
    );
    assert_eq!(tab.panes[0].buf.rope().to_string(), "hello world\n");
    assert_eq!(tab.panes[1].buf.rope().to_string(), "hello world\n");
}

#[test]
fn effective_pane_splits_enforces_min_width_and_falls_back_to_even() {
    let close = |a: &[f32], b: &[f32]| a.len() == b.len() && a.iter().zip(b).all(|(x, y)| (x - y).abs() < 1e-5);
    // Within bounds: kept as-is.
    assert!(close(&effective_pane_splits(&[0.3], 2, 1000.0, 100.0), &[0.3]));
    // Too far left/right: clamped to keep each pane >= min width.
    assert!(close(&effective_pane_splits(&[0.01], 2, 1000.0, 100.0), &[0.1]));
    assert!(close(&effective_pane_splits(&[0.99], 2, 1000.0, 100.0), &[0.9]));
    // 3-way: bars squeezed together are pushed apart.
    assert!(close(&effective_pane_splits(&[0.5, 0.5], 3, 1000.0, 100.0), &[0.5, 0.6]));
    assert!(close(&effective_pane_splits(&[0.95, 0.99], 3, 1000.0, 100.0), &[0.8, 0.9]));
    // Malformed request or impossible minimums: even split.
    assert!(close(&effective_pane_splits(&[0.3], 3, 1000.0, 100.0), &[1.0 / 3.0, 2.0 / 3.0]));
    assert!(close(&effective_pane_splits(&[f32::NAN], 2, 1000.0, 100.0), &[0.5]));
    assert!(close(&effective_pane_splits(&[0.2], 2, 150.0, 100.0), &[0.5]));
}

#[test]
fn drag_pane_split_clamps_between_neighbours() {
    let mut splits = vec![0.3, 0.6];
    drag_pane_split(&mut splits, 0, 0.0, 1000.0, 100.0);
    assert!((splits[0] - 0.1).abs() < 1e-5);
    drag_pane_split(&mut splits, 0, 0.9, 1000.0, 100.0);
    assert!((splits[0] - 0.5).abs() < 1e-5);
    drag_pane_split(&mut splits, 1, 1.0, 1000.0, 100.0);
    assert!((splits[1] - 0.9).abs() < 1e-5);
    drag_pane_split(&mut splits, 1, 0.7, 1000.0, 100.0);
    assert_eq!(splits.len(), 2);
    assert!((splits[0] - 0.5).abs() < 1e-5 && (splits[1] - 0.7).abs() < 1e-5);
}

#[test]
fn compute_diff_layout_applies_splits() {
    let full = Rect::from_min_size(Pos2::ZERO, vec2(1000.0 + LINK_MAP_WIDTH, 500.0));
    let (_, _, panes, links) = compute_diff_layout(full, 2, false, &[0.25], 100.0);
    assert!((panes[0].width() - 250.0).abs() < 1e-3);
    assert!((panes[1].width() - 750.0).abs() < 1e-3);
    assert!((links[0].left() - 250.0).abs() < 1e-3);
    assert!((panes[1].right() - full.right()).abs() < 1e-3);
}

#[test]
fn dragging_link_map_bar_resizes_panes_and_persists_on_release() {
    let ctx = egui::Context::default();
    let mut tab = make_two_way_tab(&ctx, "same\n", "same\n");
    let mut prefs = FileDiffSettings::default();
    let mut appearance = TestAppearance::default();
    let palette = Palette::dark();
    let ext = ExternalEditorConfig {
        use_default_system_editor: true,
        command: String::new(),
    };
    let screen = Rect::from_min_size(Pos2::ZERO, vec2(960.0, 600.0));
    let mut run_frame = |tab: &mut FileDiffTab, appearance: &mut TestAppearance, events: Vec<egui::Event>| {
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let mut diff_appearance = appearance.borrow();
                    tab.show(
                        ui,
                        &mut prefs,
                        &mut diff_appearance,
                        &palette,
                        0,
                        EditorViewOptions::default(),
                        &ext,
                        true,
                    );
                });
            },
        );
    };
    let button = |pos: Pos2, pressed: bool| egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: Modifiers::NONE,
    };

    run_frame(&mut tab, &mut appearance, Vec::new());
    run_frame(&mut tab, &mut appearance, Vec::new());
    // The link map sits in the middle of the window with an even split.
    let start = Pos2::new(480.0, 300.0);
    run_frame(&mut tab, &mut appearance, vec![egui::Event::PointerMoved(start), button(start, true)]);
    for x in [470.0, 420.0, 340.0, 300.0] {
        run_frame(&mut tab, &mut appearance, vec![egui::Event::PointerMoved(Pos2::new(x, 300.0))]);
    }
    assert!(tab.split_drag.is_some(), "drag should be in progress");
    assert_eq!(appearance.pane_splits.two_way, 0.5, "settings are written only on release");
    let end = Pos2::new(300.0, 300.0);
    run_frame(&mut tab, &mut appearance, vec![button(end, false)]);
    assert!(tab.split_drag.is_none());
    let split = appearance.pane_splits.two_way;
    assert!(split < 0.35 && split > 0.25, "unexpected split {split}");

    // Dragging far past the window edge clamps to the minimum pane width.
    let start = Pos2::new(300.0, 300.0);
    run_frame(&mut tab, &mut appearance, vec![egui::Event::PointerMoved(start), button(start, true)]);
    for x in [290.0, 200.0, 0.0] {
        run_frame(&mut tab, &mut appearance, vec![egui::Event::PointerMoved(Pos2::new(x, 300.0))]);
    }
    run_frame(&mut tab, &mut appearance, vec![button(Pos2::new(0.0, 300.0), false)]);
    let split = appearance.pane_splits.two_way;
    assert!(split > 0.05 && split < 0.25, "unexpected clamped split {split}");

    // Double-clicking a bar restores the default split.
    let panel_margin = ctx.style().spacing.window_margin.leftf();
    let full_w = screen.width() - panel_margin * 2.0;
    let map_w = if tab.show_overview_map { super::link_map::DIFFMAP_WIDTH } else { 0.0 };
    let avail = super::bars::pane_area_width(full_w, 2, tab.show_overview_map);
    let bar_center = panel_margin + map_w + split * avail + LINK_MAP_WIDTH / 2.0;
    let pos = Pos2::new(bar_center, 300.0);
    let click = vec![egui::Event::PointerMoved(pos), button(pos, true), button(pos, false)];
    run_frame(&mut tab, &mut appearance, click.clone());
    run_frame(&mut tab, &mut appearance, click);
    assert_eq!(appearance.pane_splits.two_way, 0.5);
}

#[test]
fn diff_view_ime_preedit_blocks_tab_and_find_bar_shortcuts() {
    let ctx = egui::Context::default();
    let mut tab = make_two_way_tab(&ctx, "hello\n", "hello\n");
    let mut prefs = FileDiffSettings::default();
    let mut appearance = TestAppearance::default();
    let palette = Palette::dark();
    let ext = ExternalEditorConfig {
        use_default_system_editor: true,
        command: String::new(),
    };
    let screen = Rect::from_min_size(Pos2::ZERO, vec2(960.0, 600.0));
    let mut run_frame = |tab: &mut FileDiffTab, events: Vec<egui::Event>| {
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let mut diff_appearance = appearance.borrow();
                    tab.show(
                        ui,
                        &mut prefs,
                        &mut diff_appearance,
                        &palette,
                        0,
                        EditorViewOptions::default(),
                        &ext,
                        true,
                    );
                });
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

    // Focus pane 0 and type an undoable edit.
    tab.focused_pane = 0;
    tab.request_focus();
    for _ in 0..3 {
        run_frame(&mut tab, vec![]);
    }
    run_frame(&mut tab, vec![egui::Event::Text("abc".into())]);
    assert_eq!(tab.panes[0].buf.rope().to_string(), "abchello\n");

    // Leave Find bar visible while pane 0 retains focus, then start IME preedit.
    tab.find_open = true;
    run_frame(
        &mut tab,
        vec![egui::Event::Ime(egui::ImeEvent::Preedit("にほん".into()))],
    );
    assert!(tab.has_active_ime_preedit());

    // Ctrl+Z and Ctrl+H must be ignored while preedit is active.
    run_frame(
        &mut tab,
        vec![
            key(Key::Z, Modifiers::COMMAND),
            key(Key::H, Modifiers::COMMAND),
        ],
    );
    assert_eq!(tab.panes[0].buf.rope().to_string(), "abchello\n");
    assert!(!tab.find_replace_mode);
    assert!(tab.has_active_ime_preedit());

    // Cancelling preedit with Escape + Disabled must keep Find bar open and clear preedit.
    run_frame(
        &mut tab,
        vec![
            key(Key::Escape, Modifiers::NONE),
            egui::Event::Ime(egui::ImeEvent::Disabled),
        ],
    );
    assert!(tab.find_open, "Escape cancelling IME preedit must not close Find bar");
    assert!(!tab.has_active_ime_preedit());

    // Subsequent Escape (no preedit) closes Find bar normally.
    run_frame(&mut tab, vec![key(Key::Escape, Modifiers::NONE)]);
    assert!(!tab.find_open);
}

#[test]
fn cancel_or_disconnect_initial_file_load_guards_against_save_and_reload_restores() {
    let dir = tempfile::tempdir().unwrap();
    let left_path = dir.path().join("left.txt");
    let right_path = dir.path().join("right.txt");
    fs::write(&left_path, "important left\n").unwrap();
    fs::write(&right_path, "important right\n").unwrap();

    let make_specs = || {
        vec![
            PaneSpec {
                label: "left.txt".into(),
                path: Some(left_path.clone()),
                save_path: Some(left_path.clone()),
                source: PaneSource::File(left_path.clone()),
                reload_source: None,
            },
            PaneSpec {
                label: "right.txt".into(),
                path: Some(right_path.clone()),
                save_path: Some(right_path.clone()),
                source: PaneSource::File(right_path.clone()),
                reload_source: None,
            },
        ]
    };

    let ctx = egui::Context::default();
    let prefs_init = FileDiffSettings::default();
    let (_hold_tx, hold_rx) = mpsc::channel();
    let mut tab = FileDiffTab::new_with_prefetched(
        &ctx,
        4201,
        "left | right".into(),
        make_specs(),
        Some(PrefetchedFileLoad {
            rx: hold_rx,
            cancel: Arc::new(LfsCancelToken::new()),
        }),
        FileDiffConfig {
            prefs: &prefs_init,
            trim_blank_lines: false,
            text_filters: Vec::new(),
            filetype_mappings: &[],
            theme_id: ThemeId::Dark,
            buffer_registry: BufferRegistry::new(),
        },
    );
    assert!(tab.is_loading());
    assert_eq!(tab.has_loaded, vec![false, false]);
    assert!(!tab.panes[0].read_only);

    let mut prefs = FileDiffSettings::default();
    let mut appearance = TestAppearance::default();
    let palette = Palette::dark();
    let ext = ExternalEditorConfig {
        use_default_system_editor: true,
        command: String::new(),
    };
    let screen = Rect::from_min_size(Pos2::ZERO, vec2(960.0, 600.0));
    let mut run_key = |tab: &mut FileDiffTab, key: Key, modifiers: Modifiers| {
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                events: vec![egui::Event::Key {
                    key,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers,
                }],
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let mut diff_appearance = appearance.borrow();
                    tab.show(
                        ui,
                        &mut prefs,
                        &mut diff_appearance,
                        &palette,
                        0,
                        EditorViewOptions::default(),
                        &ext,
                        true,
                    );
                });
            },
        );
    };

    run_key(&mut tab, Key::Escape, Modifiers::NONE);
    assert!(!tab.is_loading());
    assert_eq!(tab.status_message.as_deref(), Some("Cancelled file load."));
    for pane in &tab.panes {
        assert!(pane.read_only);
        assert_eq!(
            pane.notice.as_deref(),
            Some("File load cancelled; press Reload (Ctrl+R) to load.")
        );
    }

    // Ctrl+S must not truncate the existing files on disk.
    run_key(&mut tab, Key::S, Modifiers::COMMAND);
    assert_eq!(fs::read_to_string(&left_path).unwrap(), "important left\n");
    assert_eq!(fs::read_to_string(&right_path).unwrap(), "important right\n");

    // Reloading later restores contents and editability.
    tab.reload_files(&ctx);
    wait_for_tab_load(&mut tab);
    assert_eq!(tab.has_loaded, vec![true, true]);
    assert!(!tab.panes[0].read_only);
    assert_eq!(tab.panes[0].notice, None);
    assert_eq!(tab.panes[0].buf.rope().to_string(), "important left\n");

    // Disconnected initial loader also marks unloaded panes read-only with a notice.
    let (drop_tx, drop_rx) = mpsc::channel();
    drop(drop_tx);
    let mut disc_tab = FileDiffTab::new_with_prefetched(
        &ctx,
        4202,
        "left | right".into(),
        make_specs(),
        Some(PrefetchedFileLoad {
            rx: drop_rx,
            cancel: Arc::new(LfsCancelToken::new()),
        }),
        FileDiffConfig {
            prefs: &prefs_init,
            trim_blank_lines: false,
            text_filters: Vec::new(),
            filetype_mappings: &[],
            theme_id: ThemeId::Dark,
            buffer_registry: BufferRegistry::new(),
        },
    );
    disc_tab.poll_background();
    assert!(disc_tab.panes[0].read_only);
    assert!(disc_tab.panes[0]
        .notice
        .as_deref()
        .is_some_and(|n| n.contains("terminated unexpectedly")));
}

#[test]
fn undo_and_redo_preserve_history_while_loading_and_restore_after_cancel() {
    let ctx = egui::Context::default();
    let mut tab = make_two_way_tab(&ctx, "a\nb\n", "x\ny\n");
    assert!(tab.panes[0].apply_hunk(0..1, "A\n"));
    tab.record_pane_edit(0);
    assert!(tab.panes[1].apply_hunk(0..1, "X\n"));
    tab.record_pane_edit(1);
    assert!(tab.undo_last());
    assert_eq!(tab.next_undo_pane(), Some(0));
    assert_eq!(tab.next_redo_pane(), Some(1));

    let (_tx, rx) = mpsc::channel();
    tab.loader_rx = Some(rx);
    tab.panes[0].loading = true;
    assert!(!tab.can_undo());
    assert!(!tab.can_redo());
    assert!(!tab.undo_last());
    assert!(!tab.redo_last());
    assert!(tab.panes[0].buf.can_undo());
    assert!(tab.panes[1].buf.can_redo());
    assert_eq!(tab.panes[0].buf.rope().to_string(), "A\nb\n");
    assert_eq!(tab.panes[1].buf.rope().to_string(), "x\ny\n");

    assert!(tab.cancel_active_load());
    assert!(tab.can_undo());
    assert!(tab.can_redo());
    assert!(tab.redo_last());
    assert_eq!(tab.panes[1].buf.rope().to_string(), "X\ny\n");
    assert!(tab.undo_last());
    assert!(tab.undo_last());
    assert_eq!(tab.panes[0].buf.rope().to_string(), "a\nb\n");
    assert_eq!(tab.panes[1].buf.rope().to_string(), "x\ny\n");
}

#[test]
fn swap_panes_under_asymmetric_wrap_to_window_preserves_logical_lines() {
    let ctx = egui::Context::default();
    let common = format!("{}\n", "c".repeat(200)).repeat(300);
    let pad = format!("{}\n", "p".repeat(200)).repeat(60);
    let mut tab = make_two_way_tab(&ctx, &common, &format!("{pad}{common}"));
    tab.lock_scroll = true;
    let mut prefs = FileDiffSettings::default();
    let mut appearance = TestAppearance {
        wrap_lines: true,
        wrap_to_window: true,
        ..TestAppearance::default()
    };
    appearance.pane_splits.set(2, &[0.3]);
    let palette = Palette::dark();
    let ext = ExternalEditorConfig {
        use_default_system_editor: true,
        command: String::new(),
    };
    let screen = Rect::from_min_size(Pos2::ZERO, vec2(1400.0, 600.0));
    let mut run_frame = |tab: &mut FileDiffTab| {
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let mut diff_appearance = appearance.borrow();
                    tab.show(
                        ui,
                        &mut prefs,
                        &mut diff_appearance,
                        &palette,
                        0,
                        EditorViewOptions::default(),
                        &ext,
                        true,
                    );
                });
            },
        );
    };

    run_frame(&mut tab);
    run_frame(&mut tab);
    assert_ne!(tab.last_wrap_width[0], tab.last_wrap_width[1]);

    let row_h = tab.last_row_height;
    let bias = tab.last_viewport_h * 0.35;
    let y0 = tab.panes[0].fractional_line_to_visual_row(100.0) * row_h - bias;
    let y1 = tab.panes[1].fractional_line_to_visual_row(160.0) * row_h - bias;
    tab.panes[0].set_scroll_y(y0);
    tab.panes[1].set_scroll_y(y1);
    tab.snapshot_scrolls();
    run_frame(&mut tab);

    let before_left = tab.panes[0].visual_row_to_fractional_line((tab.panes[0].scroll_y + bias) / row_h);
    let before_right = tab.panes[1].visual_row_to_fractional_line((tab.panes[1].scroll_y + bias) / row_h);
    assert!((before_right - before_left).abs() > 40.0);

    tab.swap_left_and_right_panes();
    // Keep `applied_generation < min_generation` across the render frame so re-anchoring
    // deterministically exercises the independent per-pane path before diffing completes.
    tab.min_generation = tab.next_generation + 10;
    run_frame(&mut tab);

    let after_left = tab.panes[0].visual_row_to_fractional_line((tab.panes[0].scroll_y + bias) / row_h);
    let after_right = tab.panes[1].visual_row_to_fractional_line((tab.panes[1].scroll_y + bias) / row_h);
    assert!(
        (after_left - before_right).abs() < 1.5,
        "swapped left pane jumped: before={before_right}, after={after_left}"
    );
    assert!(
        (after_right - before_left).abs() < 1.5,
        "swapped right pane jumped: before={before_left}, after={after_right}"
    );
}

#[test]
fn loading_chrome_defers_pending_jump_first_until_first_show_with_real_metrics() {
    let dir = tempfile::tempdir().unwrap();
    let left_path = dir.path().join("a.txt");
    let right_path = dir.path().join("b.txt");
    let head = format!("{}\n", "a".repeat(180)).repeat(100);
    let tail = format!("{}\n", "b".repeat(180)).repeat(60);
    fs::write(&left_path, format!("{head}LEFT\n{tail}")).unwrap();
    fs::write(&right_path, format!("{head}RIGHT\n{tail}")).unwrap();

    let ctx = egui::Context::default();
    let mut tab = FileDiffTab::new(
        &ctx,
        4203,
        "a | b".into(),
        vec![
            PaneSpec {
                label: "a.txt".into(),
                path: Some(left_path.clone()),
                save_path: Some(left_path),
                source: PaneSource::File(dir.path().join("a.txt")),
                reload_source: None,
            },
            PaneSpec {
                label: "b.txt".into(),
                path: Some(right_path.clone()),
                save_path: Some(right_path),
                source: PaneSource::File(dir.path().join("b.txt")),
                reload_source: None,
            },
        ],
        &FileDiffSettings::default(),
        false,
        Vec::new(),
        &[],
        ThemeId::Dark,
    );
    let palette = Palette::dark();
    let splits = crate::settings::DiffPaneSplits::default();
    let screen = Rect::from_min_size(Pos2::ZERO, vec2(1000.0, 800.0));
    for _ in 0..300 {
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    tab.show_loading_chrome(ui, &splits, &palette);
                });
            },
        );
        if !tab.is_loading() && !tab.diff_pending {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!tab.is_loading() && !tab.diff_pending);
    assert!(tab.pending_jump_first);
    assert!(!tab.layout_initialized);
    assert_eq!(tab.view.active_nav, None);
    assert_eq!(tab.panes[0].scroll_y, 0.0);
    assert_eq!(tab.panes[0].cursor.line, 0);

    let mut prefs = FileDiffSettings::default();
    let mut appearance = TestAppearance {
        font_size: 22.0,
        wrap_lines: true,
        wrap_to_window: false,
        wrap_width: 40,
        ..TestAppearance::default()
    };
    let ext = ExternalEditorConfig {
        use_default_system_editor: true,
        command: String::new(),
    };
    let _ = ctx.run(
        egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let mut diff_appearance = appearance.borrow();
                tab.show(
                    ui,
                    &mut prefs,
                    &mut diff_appearance,
                    &palette,
                    0,
                    EditorViewOptions::default(),
                    &ext,
                    true,
                );
            });
        },
    );
    assert!(!tab.pending_jump_first);
    assert!(tab.layout_initialized);
    assert_eq!(tab.view.active_nav, Some(0));
    assert_eq!(tab.panes[0].cursor.line, 100);
    assert!(tab.panes[0].line_to_visual_start(100) > 100);
    let placeholder_scroll = (100.0 * 17.0 - 400.0 * 0.35_f32).max(0.0);
    assert!(
        tab.panes[0].scroll_y > placeholder_scroll * 2.0,
        "expected jump using wrapped real metrics, got scroll_y={}",
        tab.panes[0].scroll_y
    );
}

#[test]
fn pane_header_defers_syntax_resolution_when_disabled_or_deferred() {
    let ctx = egui::Context::default();
    let mut tab = FileDiffTab::new(
        &ctx,
        4204,
        "a.rs | b.rs".into(),
        vec![
            PaneSpec {
                label: "a.rs".into(),
                path: Some(PathBuf::from("a.rs")),
                save_path: None,
                source: PaneSource::Empty {
                    notice: None,
                    read_only: false,
                },
                reload_source: None,
            },
            PaneSpec {
                label: "b.rs".into(),
                path: Some(PathBuf::from("b.rs")),
                save_path: None,
                source: PaneSource::Empty {
                    notice: None,
                    read_only: false,
                },
                reload_source: None,
            },
        ],
        &FileDiffSettings::default(),
        false,
        Vec::new(),
        &[],
        ThemeId::Dark,
    );
    let mut prefs = FileDiffSettings::default();
    let mut appearance = TestAppearance {
        syntax_highlight: false,
        ..TestAppearance::default()
    };
    let palette = Palette::dark();
    let ext = ExternalEditorConfig {
        use_default_system_editor: true,
        command: String::new(),
    };
    let screen = Rect::from_min_size(Pos2::ZERO, vec2(960.0, 600.0));
    let mut run = |tab: &mut FileDiffTab, app_syn: bool, opts_syn: bool| {
        appearance.syntax_highlight = app_syn;
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let mut diff_appearance = appearance.borrow();
                    tab.show(
                        ui,
                        &mut prefs,
                        &mut diff_appearance,
                        &palette,
                        0,
                        EditorViewOptions {
                            syntax_highlight: opts_syn,
                            ..EditorViewOptions::default()
                        },
                        &ext,
                        true,
                    );
                });
            },
        );
    };

    assert!(!tab.panes[0].syntax.has_resolved_target());
    run(&mut tab, false, false);
    assert!(!tab.panes[0].syntax.has_resolved_target());
    run(&mut tab, true, false);
    assert!(!tab.panes[0].syntax.has_resolved_target());
    run(&mut tab, true, true);
    assert!(tab.panes[0].syntax.has_resolved_target());
}

#[test]
fn text_filter_backtrack_limit_surfaces_warning_once_per_filter_config() {
    let ctx = egui::Context::default();
    let left = format!("ok\n{}\n", "ab".repeat(28));
    let mut tab = make_two_way_tab(&ctx, &left, "ok\nother\n");
    let runaway = TextFilterRule {
        active: true,
        name: "Runaway".into(),
        pattern: r"^(?:ok|(?i)(?:a|b|ab)*(?>c))".into(),
    };
    let direct = crate::diff_engine::compute_diff(
        1,
        &[tab.panes[0].buf.rope().clone(), tab.panes[1].buf.rope().clone()],
        vec![1, 1],
        DiffOptions {
            text_filters: vec![runaway.clone()],
            ..DiffOptions::default()
        },
    );
    assert!(direct.text_filter_warning);

    let wait_diff = |tab: &mut FileDiffTab| {
        for _ in 0..400 {
            tab.poll_background();
            if !tab.diff_pending {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("timed out waiting for diff");
    };

    tab.set_text_filter_options(false, vec![runaway.clone()]);
    tab.schedule_diff(Duration::ZERO);
    wait_diff(&mut tab);
    assert_eq!(tab.status_message.as_deref(), Some(TEXT_FILTER_WARNING_MSG));

    tab.status_message = None;
    tab.schedule_diff(Duration::ZERO);
    wait_diff(&mut tab);
    assert_eq!(tab.status_message, None);

    tab.set_text_filter_options(false, Vec::new());
    tab.set_text_filter_options(false, vec![runaway]);
    tab.schedule_diff(Duration::ZERO);
    wait_diff(&mut tab);
    assert_eq!(tab.status_message.as_deref(), Some(TEXT_FILTER_WARNING_MSG));
}

#[test]
fn find_and_replace_enter_require_shortcuts_enabled_and_diffmap_tracks_tab_width() {
    let ctx = egui::Context::default();
    let mut tab = make_two_way_tab(&ctx, "foo\nfoo\n", "foo\nfoo\n");
    let mut prefs = FileDiffSettings::default();
    let mut appearance = TestAppearance::default();
    let palette = Palette::dark();
    let ext = ExternalEditorConfig {
        use_default_system_editor: true,
        command: String::new(),
    };
    let screen = Rect::from_min_size(Pos2::ZERO, vec2(960.0, 600.0));
    let mut run = |tab: &mut FileDiffTab,
                   appearance: &mut TestAppearance,
                   opts: EditorViewOptions,
                   events: Vec<egui::Event>,
                   shortcuts_enabled: bool| {
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let mut diff_appearance = appearance.borrow();
                    tab.show(
                        ui,
                        &mut prefs,
                        &mut diff_appearance,
                        &palette,
                        0,
                        opts,
                        &ext,
                        shortcuts_enabled,
                    );
                });
            },
        );
    };
    let enter = || egui::Event::Key {
        key: Key::Enter,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::NONE,
    };

    tab.find_open = true;
    tab.find_query = "foo".into();
    tab.find_focus_pending = true;
    run(&mut tab, &mut appearance, EditorViewOptions::default(), vec![], true);
    tab.panes[0].search_match = None;
    run(&mut tab, &mut appearance, EditorViewOptions::default(), vec![enter()], false);
    assert_eq!(tab.panes[0].search_match, None);

    tab.find_replace_mode = true;
    tab.replace_query = "bar".into();
    tab.replace_focus_pending = true;
    tab.panes[0].anchor = Some(crate::text_buf::Pos { line: 0, col: 0 });
    tab.panes[0].cursor = crate::text_buf::Pos { line: 0, col: 3 };
    run(&mut tab, &mut appearance, EditorViewOptions::default(), vec![], true);
    run(&mut tab, &mut appearance, EditorViewOptions::default(), vec![enter()], false);
    assert_eq!(tab.panes[0].buf.rope().to_string(), "foo\nfoo\n");

    // Diffmap cache invalidates when `tab_width` changes even if `total_visual_rows` is unchanged.
    let line_a = "\txxxx\n";
    let line_b = "1234\tx\n";
    let left = format!("{}DIFF_L\n{}", line_a.repeat(20), line_b.repeat(20));
    let right = format!("{}DIFF_R\n{}", line_a.repeat(20), line_b.repeat(20));
    let mut map_tab = make_two_way_tab(&ctx, &left, &right);
    let mut map_appearance = TestAppearance {
        wrap_lines: true,
        wrap_to_window: false,
        wrap_width: 8,
        ..TestAppearance::default()
    };
    let opts4 = EditorViewOptions {
        tab_width: 4,
        ..EditorViewOptions::default()
    };
    let opts6 = EditorViewOptions {
        tab_width: 6,
        ..EditorViewOptions::default()
    };
    run(&mut map_tab, &mut map_appearance, opts4, vec![], true);
    let rows_4 = map_tab.panes[0].total_visual_rows();
    let runs_4 = map_tab.diffmap_cache[0].runs.clone();
    assert!(!runs_4.is_empty());
    assert_eq!(map_tab.diffmap_cache[0].tab_width, 4);

    run(&mut map_tab, &mut map_appearance, opts6, vec![], true);
    assert_eq!(map_tab.panes[0].total_visual_rows(), rows_4);
    assert_eq!(map_tab.diffmap_cache[0].tab_width, 6);
    assert_ne!(map_tab.diffmap_cache[0].runs, runs_4);
}

#[test]
fn markdown_diff_supports_toolbar_and_per_pane_preview_toggle_and_swap() {
    let dir = tempfile::tempdir().unwrap();
    let left_md = dir.path().join("left.md");
    let right_md = dir.path().join("right.md");
    fs::write(&left_md, "# Left Heading\n\nOld text.\n").unwrap();
    fs::write(&right_md, "# Right Heading\n\n**New** text.\n").unwrap();

    let ctx = egui::Context::default();
    let specs = vec![
        PaneSpec {
            label: "left.md".into(),
            path: Some(left_md.clone()),
            save_path: Some(left_md.clone()),
            source: PaneSource::File(left_md),
            reload_source: None,
        },
        PaneSpec {
            label: "right.md".into(),
            path: Some(right_md.clone()),
            save_path: Some(right_md.clone()),
            source: PaneSource::File(right_md),
            reload_source: None,
        },
    ];
    let mut tab = FileDiffTab::new(
        &ctx,
        901,
        "left.md | right.md".into(),
        specs,
        &FileDiffSettings::default(),
        false,
        Vec::new(),
        &[],
        ThemeId::Dark,
    );
    let mut prefs = FileDiffSettings::default();
    let mut appearance = TestAppearance::default();
    let palette = Palette::dark();
    let ext = ExternalEditorConfig {
        use_default_system_editor: true,
        command: String::new(),
    };
    let screen = Rect::from_min_size(Pos2::ZERO, vec2(1200.0, 600.0));
    let mut run = |tab: &mut FileDiffTab, events: Vec<egui::Event>| {
        ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let mut app_ref = appearance.borrow();
                    tab.show(
                        ui,
                        &mut prefs,
                        &mut app_ref,
                        &palette,
                        0,
                        EditorViewOptions::default(),
                        &ext,
                        true,
                    );
                });
            },
        )
    };

    for _ in 0..200 {
        let _ = run(&mut tab, Vec::new());
        if !tab.is_loading() {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(!tab.is_loading());
    assert!(!tab.any_markdown_preview());

    // Alt+M toggles all panes into rendered Markdown preview.
    let alt_m = egui::Event::Key {
        key: Key::M,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::ALT,
    };
    let _ = run(&mut tab, vec![alt_m.clone()]);
    assert!(tab.is_pane_markdown_preview(0));
    assert!(tab.is_pane_markdown_preview(1));

    // Render one full frame with both panes in Markdown preview mode.
    let _ = run(&mut tab, Vec::new());

    // Toggle only pane 0 back to raw editor and verify swap carries per-pane state.
    tab.pane_markdown_preview[0] = false;
    let _ = run(&mut tab, Vec::new());
    assert!(!tab.is_pane_markdown_preview(0));
    assert!(tab.is_pane_markdown_preview(1));

    tab.swap_left_and_right_panes();
    assert!(tab.is_pane_markdown_preview(0));
    assert!(!tab.is_pane_markdown_preview(1));

    // Alt+M again turns off all active previews.
    let _ = run(&mut tab, vec![alt_m.clone()]);
    assert!(!tab.any_markdown_preview());

    // Reloading while in Markdown preview refreshes the cached preview text even
    // though `set_buffer` resets `TextBuffer::revision` back to 1.
    let _ = run(&mut tab, vec![alt_m]);
    assert!(tab.is_pane_markdown_preview(0));
    let _ = run(&mut tab, Vec::new());
    fs::write(dir.path().join("left.md"), "# Reloaded Heading\n\nFresh content.\n").unwrap();
    tab.reload_files(&ctx);
    for _ in 0..200 {
        let _ = run(&mut tab, Vec::new());
        if !tab.is_loading() {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let has_text = |shapes: &[egui::epaint::ClippedShape], needle: &str| {
        fn visit(shape: &egui::epaint::Shape, needle: &str) -> bool {
            match shape {
                egui::epaint::Shape::Text(ts) => ts.galley.text().contains(needle),
                egui::epaint::Shape::Vec(list) => list.iter().any(|s| visit(s, needle)),
                _ => false,
            }
        }
        shapes.iter().any(|cs| visit(&cs.shape, needle))
    };

    let out_reloaded = run(&mut tab, Vec::new());
    assert!(
        has_text(&out_reloaded.shapes, "Reloaded Heading"),
        "reloaded Markdown preview should render updated text rather than stale cache"
    );

    // Chunk shortcuts (e.g. Alt+Delete) must not mutate hidden buffers while in preview.
    let before_left = tab.panes[0].buf.rope().to_string();
    let before_right = tab.panes[1].buf.rope().to_string();
    tab.focused_pane = 0;
    let alt_del = egui::Event::Key {
        key: Key::Delete,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::ALT,
    };
    let _ = run(&mut tab, vec![alt_del]);
    assert_eq!(tab.panes[0].buf.rope().to_string(), before_left);
    assert_eq!(tab.panes[1].buf.rope().to_string(), before_right);

    // Clicking inside rendered preview pane 1 updates focused_pane reliably.
    let click_right = Pos2::new(screen.width() * 0.75, screen.height() * 0.5);
    let _ = run(
        &mut tab,
        vec![
            egui::Event::PointerMoved(click_right),
            egui::Event::PointerButton {
                pos: click_right,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: Modifiers::NONE,
            },
            egui::Event::PointerButton {
                pos: click_right,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: Modifiers::NONE,
            },
        ],
    );
    assert_eq!(tab.focused_pane, 1);

    // Ctrl+F switches the focused pane back to raw editor mode so matches are visible.
    let ctrl_f = egui::Event::Key {
        key: Key::F,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::COMMAND,
    };
    let _ = run(&mut tab, vec![ctrl_f]);
    assert!(!tab.is_pane_markdown_preview(1));
    assert!(tab.is_pane_markdown_preview(0));

    // Pane header hides `Ln X, Col Y` when `markdown_preview == Some(true)` and shows `MD`.
    let narrow = Rect::from_min_size(Pos2::ZERO, vec2(260.0, 120.0));
    let hdr_out = ctx.run(
        egui::RawInput {
            screen_rect: Some(narrow),
            ..Default::default()
        },
        |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let _ = show_pane_header(
                    ui,
                    tab.id,
                    0,
                    &tab.panes[0],
                    &tab.lfs_states[0],
                    false,
                    false,
                    true,
                    true,
                    false,
                    Some(true),
                    narrow,
                    &palette,
                );
            });
        },
    );
    assert!(has_text(&hdr_out.shapes, "MD"));
    assert!(!has_text(&hdr_out.shapes, "Ln 1, Col 1"));
}

#[test]
fn markdown_diff_preview_pane_scrolls_with_keyboard_only_for_focused_pane() {
    let dir = tempfile::tempdir().unwrap();
    let left_md = dir.path().join("left.md");
    let right_md = dir.path().join("right.md");
    let mut long_md = String::from("# Long Markdown\n\n");
    for i in 1..=100 {
        long_md.push_str(&format!("- Line item {i}\n"));
    }
    fs::write(&left_md, &long_md).unwrap();
    fs::write(&right_md, &long_md).unwrap();

    let ctx = egui::Context::default();
    let specs = vec![
        PaneSpec {
            label: "left.md".into(),
            path: Some(left_md.clone()),
            save_path: Some(left_md.clone()),
            source: PaneSource::File(left_md),
            reload_source: None,
        },
        PaneSpec {
            label: "right.md".into(),
            path: Some(right_md.clone()),
            save_path: Some(right_md.clone()),
            source: PaneSource::File(right_md),
            reload_source: None,
        },
    ];
    let mut tab = FileDiffTab::new(
        &ctx,
        902,
        "left.md | right.md".into(),
        specs,
        &FileDiffSettings::default(),
        false,
        Vec::new(),
        &[],
        ThemeId::Dark,
    );
    let mut prefs = FileDiffSettings::default();
    let mut appearance = TestAppearance::default();
    let palette = Palette::dark();
    let ext = ExternalEditorConfig {
        use_default_system_editor: true,
        command: String::new(),
    };
    let screen = Rect::from_min_size(Pos2::ZERO, vec2(1000.0, 360.0));
    let key_evt = |key: Key, modifiers: Modifiers| egui::Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers,
    };
    let mut run = |tab: &mut FileDiffTab, events: Vec<egui::Event>| {
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let mut app_ref = appearance.borrow();
                    tab.show(
                        ui,
                        &mut prefs,
                        &mut app_ref,
                        &palette,
                        0,
                        EditorViewOptions::default(),
                        &ext,
                        true,
                    );
                });
            },
        );
    };

    for _ in 0..200 {
        run(&mut tab, Vec::new());
        if !tab.is_loading() {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }

    // Enter Markdown preview via Alt+M (focused pane is 0).
    tab.focused_pane = 0;
    run(&mut tab, vec![key_evt(Key::M, Modifiers::ALT)]);
    run(&mut tab, Vec::new());
    run(&mut tab, Vec::new());
    assert!(tab.pane_markdown_scroll_states[0].max_scroll_y() > 300.0);

    // Space and End scroll only focused pane 0, leaving pane 1 at top.
    run(&mut tab, vec![key_evt(Key::Space, Modifiers::NONE)]);
    assert!(tab.pane_markdown_scroll_states[0].scroll_y() > 0.0);
    assert_eq!(tab.pane_markdown_scroll_states[1].scroll_y(), 0.0);

    run(&mut tab, vec![key_evt(Key::End, Modifiers::NONE)]);
    let max_0 = tab.pane_markdown_scroll_states[0].max_scroll_y();
    assert!((tab.pane_markdown_scroll_states[0].scroll_y() - max_0).abs() < 1.0);
    assert_eq!(tab.pane_markdown_scroll_states[1].scroll_y(), 0.0);

    run(&mut tab, vec![key_evt(Key::Home, Modifiers::NONE)]);
    assert_eq!(tab.pane_markdown_scroll_states[0].scroll_y(), 0.0);

    // Clicking inside pane 1 switches keyboard scrolling to pane 1.
    let click_right = Pos2::new(screen.width() * 0.75, screen.height() * 0.6);
    run(
        &mut tab,
        vec![
            egui::Event::PointerMoved(click_right),
            egui::Event::PointerButton {
                pos: click_right,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: Modifiers::NONE,
            },
            egui::Event::PointerButton {
                pos: click_right,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: Modifiers::NONE,
            },
        ],
    );
    assert_eq!(tab.focused_pane, 1);
    run(&mut tab, vec![key_evt(Key::PageDown, Modifiers::NONE)]);
    assert_eq!(tab.pane_markdown_scroll_states[0].scroll_y(), 0.0);
    assert!(tab.pane_markdown_scroll_states[1].scroll_y() > 0.0);

    run(&mut tab, vec![key_evt(Key::Space, Modifiers::SHIFT)]);
    assert_eq!(tab.pane_markdown_scroll_states[1].scroll_y(), 0.0);

    // Alt+PageUp switches focus back to pane 0, and Alt+\ swaps panes cleanly.
    run(&mut tab, vec![key_evt(Key::PageUp, Modifiers::ALT)]);
    run(&mut tab, Vec::new());
    assert_eq!(tab.focused_pane, 0);
    run(&mut tab, vec![key_evt(Key::End, Modifiers::NONE)]);
    assert!(tab.pane_markdown_scroll_states[0].scroll_y() > 300.0);

    run(&mut tab, vec![key_evt(Key::Backslash, Modifiers::ALT)]);
    run(&mut tab, Vec::new());
    assert_eq!(tab.focused_pane, 1);
    assert!(tab.pane_markdown_scroll_states[1].scroll_y() > 300.0);
    run(&mut tab, vec![key_evt(Key::Home, Modifiers::NONE)]);
    assert_eq!(tab.pane_markdown_scroll_states[1].scroll_y(), 0.0);

    // Programmatic focus transfer from another widget (such as pressing Space on
    // the toolbar "Markdown" button) must NOT also page down on the same frame.
    run(&mut tab, vec![key_evt(Key::M, Modifiers::ALT)]);
    assert!(!tab.any_markdown_preview());
    let other_btn = Id::new("toolbar_markdown_btn");
    ctx.memory_mut(|m| m.request_focus(other_btn));
    tab.toggle_all_markdown_preview();
    run(
        &mut tab,
        vec![
            key_evt(Key::Space, Modifiers::NONE),
            egui::Event::Text(" ".into()),
        ],
    );
    assert!(tab.any_markdown_preview());
    assert_eq!(
        tab.pane_markdown_scroll_states[tab.focused_pane].scroll_y(),
        0.0,
        "Space activating a toolbar button must not leak into Markdown page-down on the same frame"
    );

    // Open modal suppresses scroll keys.
    run(&mut tab, Vec::new());
    tab.pending_modal = Some(FileDiffModal::Reload);
    run(&mut tab, vec![key_evt(Key::End, Modifiers::NONE)]);
    assert_eq!(
        tab.pane_markdown_scroll_states[tab.focused_pane].scroll_y(),
        0.0,
        "scroll keys must be suppressed while a modal is open"
    );
}

#[test]
fn shared_lfs_pointer_refreshes_across_tabs_on_save_and_isolates_cache_miss_notice() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    run_git_test(root, &["init", "-q"]);
    run_git_test(root, &["config", "user.name", "Test"]);
    run_git_test(root, &["config", "user.email", "test@example.com"]);

    let oid = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let ptr_text = format!(
        "version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize 12\n"
    );
    let obj_dir = root
        .join(".git/lfs/objects")
        .join(&oid[0..2])
        .join(&oid[2..4]);
    fs::create_dir_all(&obj_dir).unwrap();
    let obj_path = obj_dir.join(oid);
    fs::write(&obj_path, "lfs content\n").unwrap();

    let asset = root.join("asset.bin");
    let other_b = root.join("b.txt");
    let other_c = root.join("c.txt");
    fs::write(&asset, &ptr_text).unwrap();
    fs::write(&other_b, "b\n").unwrap();
    fs::write(&other_c, "c\n").unwrap();

    let ctx = egui::Context::default();
    let prefs = FileDiffSettings::default();
    let registry = BufferRegistry::new();
    let make_tab = |id: u64, other: &Path| {
        FileDiffTab::new_with_prefetched(
            &ctx,
            id,
            "asset | other".into(),
            vec![
                PaneSpec {
                    label: "asset.bin".into(),
                    path: Some(asset.clone()),
                    save_path: Some(asset.clone()),
                    source: PaneSource::File(asset.clone()),
                    reload_source: None,
                },
                PaneSpec {
                    label: "other".into(),
                    path: Some(other.to_path_buf()),
                    save_path: Some(other.to_path_buf()),
                    source: PaneSource::File(other.to_path_buf()),
                    reload_source: None,
                },
            ],
            None,
            FileDiffConfig {
                prefs: &prefs,
                trim_blank_lines: false,
                text_filters: Vec::new(),
                filetype_mappings: &[],
                theme_id: ThemeId::Dark,
                buffer_registry: registry.clone(),
            },
        )
    };

    let mut tab0 = make_tab(9001, &other_b);
    wait_for_tab_load(&mut tab0);
    let mut tab1 = make_tab(9002, &other_c);
    wait_for_tab_load(&mut tab1);
    assert!(tab0.lfs_states[0].info.is_some());
    assert!(tab1.lfs_states[0].info.is_some());

    // Toggle LFS content on Tab 0 (detaches into standalone content buffer), then remove
    // the local cache object and reload Tab 0: Tab 0 gets the fallback/missing notice while
    // Tab 1's shared pointer buffer stays clean with no leaked notice.
    tab0.toggle_pane_lfs_content(&ctx, 0, true);
    wait_for_tab_load(&mut tab0);
    assert!(tab0.lfs_states[0].showing_content);
    assert_eq!(tab0.panes[0].buf.rope().to_string(), "lfs content\n");
    assert_eq!(tab1.panes[0].buf.rope().to_string(), ptr_text);

    fs::remove_file(&obj_path).unwrap();
    tab0.reload_files(&ctx);
    wait_for_tab_load(&mut tab0);
    assert!(tab0.panes[0]
        .notice
        .as_deref()
        .is_some_and(|n| n.contains("LFS object not in local cache")));
    tab1.sync_shared_panes();
    assert_eq!(tab1.panes[0].notice, None);

    // Switch Tab 0 back to LFS pointer view (re-adopts shared buffer), then edit asset.bin
    // into plain text in Tab 0 and save: Tab 1 must refresh its LFS info to `None` on sync.
    tab0.toggle_pane_lfs_content(&ctx, 0, false);
    wait_for_tab_load(&mut tab0);
    assert!(!tab0.lfs_states[0].showing_content);
    assert!(tab0.panes[0].buf.ptr_eq(&tab1.panes[0].buf));

    assert!(tab0.panes[0].replace_content("plain text now\n"));
    assert!(tab0.save_all());
    assert!(tab0.lfs_states[0].info.is_none());

    tab1.sync_shared_panes();
    assert!(
        tab1.lfs_states[0].info.is_none(),
        "sibling tab must clear stale LFS pointer info after another tab saves plain text"
    );
}
