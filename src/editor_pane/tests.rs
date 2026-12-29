use super::line_layout::{
    build_line_layout_jobs, build_line_layout_jobs_for_row, expand_tabs, slice_char_segments,
    splice_preedit_into_layout_job, MAX_UNWRAPPED_LAYOUT_BYTES, TRUNCATED_LINE_SUFFIX,
};
use super::wrap_layout::WrapLayout;
use super::*;
use eframe::egui::{CentralPanel, PointerButton, RawInput};

fn run_pane_frame_with_opts(
    ctx: &egui::Context,
    pane: &mut EditorPane,
    id: Id,
    raw_input: RawInput,
    request_focus: bool,
    view_opts: EditorViewOptions,
) -> PaneRenderOutput {
    let mut out = None;
    let _ = ctx.run(raw_input, |ctx| {
        let palette = Palette::dark();
        let font_id = FontId::monospace(13.0);
        CentralPanel::default().show(ctx, |ui| {
            let rect = Rect::from_min_size(Pos2::ZERO, vec2(400.0, 200.0));
            out = Some(pane.show(
                ui,
                id,
                &font_id,
                0,
                view_opts,
                &palette,
                rect,
                request_focus,
                true,
                EditorContextMenuState::default(),
                |_| RowDecoration::default(),
            ));
        });
    });
    out.unwrap()
}

fn run_pane_frame(
    ctx: &egui::Context,
    pane: &mut EditorPane,
    id: Id,
    raw_input: RawInput,
    request_focus: bool,
) -> PaneRenderOutput {
    run_pane_frame_with_opts(
        ctx,
        pane,
        id,
        raw_input,
        request_focus,
        EditorViewOptions::default(),
    )
}

fn key_event(key: Key) -> Event {
    Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::NONE,
    }
}

#[test]
fn click_retains_focus_and_edits_without_space_or_enter_moving_caret() {
    let ctx = egui::Context::default();
    let id = Id::new("test_editor_pane");
    let mappings = CompiledFiletypeMappings::default();
    let mut pane = EditorPane::new("test".into(), None, None, false, &mappings, ThemeId::Dark);
    pane.set_buffer(TextBuffer::new(), None, &mappings);

    // Initial frame to establish layout geometry.
    run_pane_frame(&ctx, &mut pane, id, RawInput::default(), false);

    // Primary mouse press inside the text viewport (past the gutter) grants focus.
    let click_pos = Pos2::new(120.0, 10.0);
    let press = RawInput {
        events: vec![
            Event::PointerMoved(click_pos),
            Event::PointerButton {
                pos: click_pos,
                button: PointerButton::Primary,
                pressed: true,
                modifiers: Modifiers::NONE,
            },
        ],
        ..Default::default()
    };
    assert!(run_pane_frame(&ctx, &mut pane, id, press, false).focused);

    let release = RawInput {
        events: vec![Event::PointerButton {
            pos: click_pos,
            button: PointerButton::Primary,
            pressed: false,
            modifiers: Modifiers::NONE,
        }],
        ..Default::default()
    };
    assert!(run_pane_frame(&ctx, &mut pane, id, release, false).focused);

    // Focus persists across an idle frame instead of being dropped by egui's dead-man's-switch.
    assert!(run_pane_frame(&ctx, &mut pane, id, RawInput::default(), false).focused);

    // Type text including Space and Enter while pointer hovers elsewhere.
    let typing = RawInput {
        events: vec![
            Event::PointerMoved(Pos2::new(45.0, 10.0)),
            Event::Text("hi".into()),
            key_event(Key::Space),
            Event::Text(" ".into()),
            key_event(Key::Enter),
            Event::Text("ok".into()),
        ],
        ..Default::default()
    };
    let out = run_pane_frame(&ctx, &mut pane, id, typing, false);
    assert!(out.edited);
    assert_eq!(pane.buf.rope().to_string(), "hi \nok");
    assert_eq!(pane.cursor, Pos { line: 1, col: 2 });
}

#[test]
fn page_down_and_page_up_scroll_full_page() {
    let ctx = egui::Context::default();
    let id = Id::new("test_editor_paging");
    let mappings = CompiledFiletypeMappings::default();
    let mut pane = EditorPane::new("test".into(), None, None, false, &mappings, ThemeId::Dark);
    let content: String = (0..200).map(|i| format!("line {i}\n")).collect();
    pane.set_buffer(TextBuffer::from_str_content(&content), None, &mappings);

    run_pane_frame(&ctx, &mut pane, id, RawInput::default(), true);
    let down = RawInput {
        events: vec![key_event(Key::PageDown)],
        ..Default::default()
    };
    run_pane_frame(&ctx, &mut pane, id, down, false);
    assert!(pane.cursor.line >= 5);
    assert!(pane.scroll_y > 0.0);

    let after_down = run_pane_frame(&ctx, &mut pane, id, RawInput::default(), false);
    assert!((after_down.used_scroll_y - pane.scroll_y).abs() < 1.0);

    let up = RawInput {
        events: vec![key_event(Key::PageUp)],
        ..Default::default()
    };
    run_pane_frame(&ctx, &mut pane, id, up, false);
    assert_eq!(pane.cursor.line, 0);
    assert_eq!(pane.scroll_y, 0.0);
}

#[test]
fn same_frame_tap_moves_caret_and_programmatic_focus_ignores_activation_key() {
    let ctx = egui::Context::default();
    let id = Id::new("test_editor_tap");
    let mappings = CompiledFiletypeMappings::default();
    let mut pane = EditorPane::new("test".into(), None, None, false, &mappings, ThemeId::Dark);
    pane.set_buffer(
        TextBuffer::from_str_content("first line\nsecond line\nthird line\n"),
        None,
        &mappings,
    );

    let first_out = run_pane_frame(&ctx, &mut pane, id, RawInput::default(), false);
    let line_two_pos = Pos2::new(100.0, first_out.row_height * 2.5);
    let tap = RawInput {
        events: vec![
            Event::PointerMoved(line_two_pos),
            Event::PointerButton {
                pos: line_two_pos,
                button: PointerButton::Primary,
                pressed: true,
                modifiers: Modifiers::NONE,
            },
            Event::PointerButton {
                pos: line_two_pos,
                button: PointerButton::Primary,
                pressed: false,
                modifiers: Modifiers::NONE,
            },
        ],
        ..Default::default()
    };
    let out = run_pane_frame(&ctx, &mut pane, id, tap, false);
    assert!(out.focused);
    assert_eq!(pane.cursor.line, 2);

    let ctx2 = egui::Context::default();
    let id2 = Id::new("test_editor_focus_key");
    let mut pane2 = EditorPane::new("test2".into(), None, None, false, &mappings, ThemeId::Dark);
    pane2.set_buffer(TextBuffer::from_str_content("keep"), None, &mappings);
    let activate = RawInput {
        events: vec![key_event(Key::Enter), Event::Text(" ".into())],
        ..Default::default()
    };
    let out2 = run_pane_frame(&ctx2, &mut pane2, id2, activate, true);
    assert!(out2.focused);
    assert!(!out2.edited);
    assert_eq!(pane2.buf.rope().to_string(), "keep");
}

#[test]
fn hard_wrap_computes_visual_rows_navigation_and_fractional_line_inverse() {
    let ctx = egui::Context::default();
    let id = Id::new("test_editor_wrap");
    let mappings = CompiledFiletypeMappings::default();
    let mut pane = EditorPane::new("test".into(), None, None, false, &mappings, ThemeId::Dark);
    // Line 0: 25 chars -> 3 visual rows at width 10; Line 1: 10 chars -> 1 visual row; Line 2: 5 chars -> 1 visual row.
    pane.set_buffer(
        TextBuffer::from_str_content("0123456789abcdefghij12345\nexact10chr\nshort"),
        None,
        &mappings,
    );
    let opts = EditorViewOptions {
        wrap_lines: true,
        wrap_width: 10,
        show_line_numbers: false,
        tab_width: 4,
        ..EditorViewOptions::default()
    };
    let out = run_pane_frame_with_opts(&ctx, &mut pane, id, RawInput::default(), true, opts);
    // Without line numbers, text viewport starts at the pane's left edge.
    assert_eq!(out.viewport_rect.left(), 0.0);
    assert_eq!(pane.total_visual_rows(), 5);
    assert_eq!(pane.line_to_visual_start(0), 0);
    assert_eq!(pane.line_to_visual_start(1), 3);
    assert_eq!(pane.line_to_visual_start(2), 4);
    assert_eq!(pane.line_to_visual_start(3), 5);

    // Fractional line <-> visual row round-trip across wrapped segments.
    for v in [0.0f32, 0.5, 1.5, 2.5, 3.5, 4.5] {
        let line_f = pane.visual_row_to_fractional_line(v);
        let round = pane.fractional_line_to_visual_row(line_f);
        assert!((round - v).abs() < 1e-4, "v={v} -> line_f={line_f} -> round={round}");
    }

    // ArrowDown steps through wrapped segments of line 0 before entering line 1.
    pane.cursor = Pos { line: 0, col: 3 };
    let down = RawInput {
        events: vec![key_event(Key::ArrowDown)],
        ..Default::default()
    };
    run_pane_frame_with_opts(&ctx, &mut pane, id, down, false, opts);
    assert_eq!(pane.cursor, Pos { line: 0, col: 13 });

    let down2 = RawInput {
        events: vec![key_event(Key::ArrowDown)],
        ..Default::default()
    };
    run_pane_frame_with_opts(&ctx, &mut pane, id, down2, false, opts);
    assert_eq!(pane.cursor, Pos { line: 0, col: 23 });

    let down3 = RawInput {
        events: vec![key_event(Key::ArrowDown)],
        ..Default::default()
    };
    run_pane_frame_with_opts(&ctx, &mut pane, id, down3, false, opts);
    assert_eq!(pane.cursor, Pos { line: 1, col: 3 });

    // ArrowUp from EOL of exact-10-char line moves to the last segment of line 0.
    pane.cursor = Pos { line: 1, col: 10 };
    pane.desired_col = None;
    let up = RawInput {
        events: vec![key_event(Key::ArrowUp)],
        ..Default::default()
    };
    run_pane_frame_with_opts(&ctx, &mut pane, id, up, false, opts);
    assert_eq!(pane.cursor, Pos { line: 0, col: 25 });
}

#[test]
fn hard_wrap_handles_multibyte_utf8_tabs_and_same_frame_edit_then_nav() {
    // Multi-byte UTF-8 segment slicing preserves char boundaries.
    let utf8 = "αβγδεζηθικλμ";
    let segs = slice_char_segments(utf8, 5, 0..3);
    let pieces: Vec<&str> = segs.into_iter().map(|(_, r)| &utf8[r]).collect();
    assert_eq!(pieces, vec!["αβγδε", "ζηθικ", "λμ"]);

    // Wrap-straddling tab: 8 ASCII chars + '\t' (vis cols 8..12) + "xy" (vis cols 12..14) at width 10.
    let ctx = egui::Context::default();
    let id = Id::new("test_editor_wrap_tab");
    let mappings = CompiledFiletypeMappings::default();
    let mut pane = EditorPane::new("test".into(), None, None, false, &mappings, ThemeId::Dark);
    pane.set_buffer(TextBuffer::from_str_content("12345678\txy\nnext"), None, &mappings);
    let opts = EditorViewOptions {
        wrap_lines: true,
        wrap_width: 10,
        show_line_numbers: true,
        tab_width: 4,
        ..EditorViewOptions::default()
    };
    run_pane_frame_with_opts(&ctx, &mut pane, id, RawInput::default(), true, opts);
    assert_eq!(pane.total_visual_rows(), 3);

    // ArrowDown from start of seg 0 lands on seg 1 past the straddling tab (raw col 9 = 'x').
    pane.cursor = Pos { line: 0, col: 0 };
    let down = RawInput {
        events: vec![key_event(Key::ArrowDown)],
        ..Default::default()
    };
    run_pane_frame_with_opts(&ctx, &mut pane, id, down, false, opts);
    assert_eq!(pane.cursor, Pos { line: 0, col: 9 });

    // ArrowUp from line 1 col 0 lands on seg 1 (not skipping back to seg 0).
    pane.cursor = Pos { line: 1, col: 0 };
    pane.desired_col = None;
    let up = RawInput {
        events: vec![key_event(Key::ArrowUp)],
        ..Default::default()
    };
    run_pane_frame_with_opts(&ctx, &mut pane, id, up, false, opts);
    assert_eq!(pane.cursor, Pos { line: 0, col: 9 });

    // Same-frame edit creating a new wrapped segment followed immediately by ArrowDown.
    let mut pane2 = EditorPane::new("test2".into(), None, None, false, &mappings, ThemeId::Dark);
    pane2.set_buffer(TextBuffer::from_str_content("short"), None, &mappings);
    let id2 = Id::new("test_editor_same_frame_wrap");
    run_pane_frame_with_opts(&ctx, &mut pane2, id2, RawInput::default(), true, opts);
    let edit_then_down = RawInput {
        events: vec![
            Event::Text("0123456789".into()),
            key_event(Key::Home),
            key_event(Key::ArrowDown),
        ],
        ..Default::default()
    };
    run_pane_frame_with_opts(&ctx, &mut pane2, id2, edit_then_down, false, opts);
    assert_eq!(pane2.total_visual_rows(), 2);
    assert_eq!(pane2.cursor, Pos { line: 0, col: 10 });
}

#[test]
fn tab_width_insert_spaces_and_show_whitespace_work_together() {
    let ctx = egui::Context::default();
    let id = Id::new("test_editor_spaces");
    let mappings = CompiledFiletypeMappings::default();
    let mut pane = EditorPane::new("test".into(), None, None, false, &mappings, ThemeId::Dark);
    pane.set_buffer(TextBuffer::from_str_content("ab"), None, &mappings);
    pane.cursor = Pos { line: 0, col: 2 };
    let opts = EditorViewOptions {
        tab_width: 8,
        insert_spaces_for_tabs: true,
        show_whitespace: true,
        ..EditorViewOptions::default()
    };
    run_pane_frame_with_opts(&ctx, &mut pane, id, RawInput::default(), true, opts);
    // One follow-up frame activates egui's focus_lock_filter (tab: true) before sending Tab.
    run_pane_frame_with_opts(&ctx, &mut pane, id, RawInput::default(), false, opts);
    let tab_input = RawInput {
        events: vec![key_event(Key::Tab)],
        ..Default::default()
    };
    let out = run_pane_frame_with_opts(&ctx, &mut pane, id, tab_input, false, opts);
    assert!(out.edited);
    // From column 2 to tab stop 8 inserts 6 spaces.
    assert_eq!(pane.buf.rope().to_string(), "ab      ");
    assert_eq!(pane.cursor, Pos { line: 0, col: 8 });

    // Show-whitespace visual expansion renders spaces as '·' and tabs as '→' without changing raw text.
    let (vis, map, _, ws_spans) = expand_tabs("a\tb c", 4, true);
    assert_eq!(vis, "a→  b·c");
    assert_eq!(map.raw_to_vis(2), 4);
    assert_eq!(ws_spans.len(), 2);
}

#[test]
fn incremental_wrap_layout_matches_full_rebuild_across_blocks_and_edits() {
    let mut initial = String::new();
    for i in 0..200 {
        let repeat = (i % 7) * 5 + 3;
        initial.push_str(&"x".repeat(repeat));
        if i % 9 == 0 {
            initial.push('\t');
            initial.push_str("tail");
        }
        initial.push('\n');
    }
    let mut buf = TextBuffer::from_str_content(&initial);
    let mut layout = WrapLayout::default();
    let wrap_w = Some(10);
    let tab_w = 4;
    layout.sync(&buf, wrap_w, tab_w);

    let verify = |buf: &TextBuffer, layout: &WrapLayout| {
        let mut reference = WrapLayout::default();
        reference.sync(buf, wrap_w, tab_w);
        let lc = buf.editor_line_count();
        assert_eq!(layout.total_visual_rows(lc), reference.total_visual_rows(lc));
        for line in 0..=lc {
            assert_eq!(
                layout.line_to_visual_start(line, lc),
                reference.line_to_visual_start(line, lc),
                "line_to_visual_start mismatch at line {line}"
            );
        }
        for vis in 0..reference.total_visual_rows(lc) {
            assert_eq!(
                layout.visual_row_to_line(vis, lc),
                reference.visual_row_to_line(vis, lc),
                "visual_row_to_line mismatch at vis {vis}"
            );
        }
    };

    verify(&buf, &layout);

    // Single-line edit crossing wrap width inside block 0 and block 2.
    let c0 = buf.pos_to_char(Pos { line: 3, col: 0 });
    buf.replace_chars(c0..c0, "0123456789abcdefghij", Pos::default(), None, EditGroup::Discrete);
    layout.sync(&buf, wrap_w, tab_w);
    verify(&buf, &layout);

    let c1 = buf.pos_to_char(Pos { line: 130, col: 2 });
    buf.replace_chars(c1..c1 + 3, "Z", Pos::default(), None, EditGroup::Discrete);
    layout.sync(&buf, wrap_w, tab_w);
    verify(&buf, &layout);

    // Multi-line insertion (Enter / paste) shifting block boundaries.
    let c2 = buf.pos_to_char(Pos { line: 63, col: 1 });
    buf.replace_chars(
        c2..c2,
        "\nshort\nthis is a much longer wrapped line\n",
        Pos::default(),
        None,
        EditGroup::Discrete,
    );
    layout.sync(&buf, wrap_w, tab_w);
    verify(&buf, &layout);

    // Multi-line deletion merging across block boundary.
    let d0 = buf.pos_to_char(Pos { line: 62, col: 2 });
    let d1 = buf.pos_to_char(Pos { line: 67, col: 1 });
    buf.replace_chars(d0..d1, "", Pos::default(), None, EditGroup::Discrete);
    layout.sync(&buf, wrap_w, tab_w);
    verify(&buf, &layout);

    // Undo and redo stay exact incrementally.
    while buf.undo().is_some() {
        layout.sync(&buf, wrap_w, tab_w);
        verify(&buf, &layout);
    }
    while buf.redo().is_some() {
        layout.sync(&buf, wrap_w, tab_w);
        verify(&buf, &layout);
    }
}

#[test]
fn loading_pane_blocks_all_editing_and_cr_paste_preserves_cr() {
    let ctx = egui::Context::default();
    let id = Id::new("test_editor_loading_and_cr");
    let mappings = CompiledFiletypeMappings::default();
    let mut pane = EditorPane::new("test".into(), None, None, false, &mappings, ThemeId::Dark);
    pane.set_buffer(TextBuffer::from_str_content("a\rb"), None, &mappings);
    pane.loading = true;
    run_pane_frame(&ctx, &mut pane, id, RawInput::default(), true);
    run_pane_frame(&ctx, &mut pane, id, RawInput::default(), false);
    let blocked = RawInput {
        events: vec![
            Event::Text("X".into()),
            Event::Paste("p\nq".into()),
            key_event(Key::Enter),
            key_event(Key::Backspace),
        ],
        ..Default::default()
    };
    let out = run_pane_frame(&ctx, &mut pane, id, blocked, false);
    assert!(!out.edited);
    assert_eq!(pane.buf.rope().to_string(), "a\rb");
    assert!(!pane.apply_hunk(0..1, "nope\r"));

    pane.loading = false;
    pane.cursor = Pos { line: 0, col: 1 };
    let paste = RawInput {
        events: vec![Event::Paste("x\r\ny\nz".into()), key_event(Key::Enter)],
        ..Default::default()
    };
    let out2 = run_pane_frame(&ctx, &mut pane, id, paste, false);
    assert!(out2.edited);
    assert_eq!(pane.buf.rope().to_string(), "ax\ry\rz\r\rb");
}

#[test]
fn disabling_syntax_highlight_clears_syntax_colors_and_invalidates_galley_cache() {
    let ctx = egui::Context::default();
    let id = Id::new("test_editor_syntax_toggle");
    let path = Some(PathBuf::from("sample.rs"));
    let mappings = CompiledFiletypeMappings::default();
    let mut pane =
        EditorPane::new("sample.rs".into(), path.clone(), path, false, &mappings, ThemeId::Dark);
    pane.set_buffer(
        TextBuffer::from_str_content("fn main() { let x = 42; }\n"),
        None,
        &mappings,
    );
    let palette = Palette::dark();

    let render = |pane: &mut EditorPane, syntax_highlight: bool| {
        let opts = EditorViewOptions {
            syntax_highlight,
            ..EditorViewOptions::default()
        };
        let _ = ctx.run(RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let rect = ui.available_rect_before_wrap();
                pane.show(
                    ui,
                    id,
                    &FontId::monospace(13.0),
                    0,
                    opts,
                    &palette,
                    rect,
                    false,
                    true,
                    EditorContextMenuState::default(),
                    |_| RowDecoration::default(),
                );
            });
        });
    };

    render(&mut pane, true);
    let highlighted_colors: Vec<Color32> = pane
        .galley_cache
        .get(&0)
        .expect("line 0 galley should be cached")
        .segments[&0]
        .job
        .sections
        .iter()
        .map(|s| s.format.color)
        .collect();
    assert!(
        highlighted_colors.iter().any(|&c| c != palette.editor_text),
        "expected syntax colors when syntax highlighting is enabled: {highlighted_colors:?}"
    );

    render(&mut pane, false);
    let plain_colors: Vec<Color32> = pane
        .galley_cache
        .get(&0)
        .expect("line 0 galley should be recached")
        .segments[&0]
        .job
        .sections
        .iter()
        .map(|s| s.format.color)
        .collect();
    assert!(
        !plain_colors.is_empty() && plain_colors.iter().all(|&c| c == palette.editor_text),
        "expected plain editor text color when syntax highlighting is disabled: {plain_colors:?}"
    );

    // Editing while disabled and re-enabling must invalidate checkpoints and restore syntax colors.
    let end = pane.buf.pos_to_char(Pos { line: 0, col: 0 });
    pane.buf.replace_chars(
        end..end,
        "pub ",
        Pos { line: 0, col: 0 },
        None,
        EditGroup::InsertWord,
    );
    render(&mut pane, false);
    render(&mut pane, true);
    let restored_colors: Vec<Color32> = pane
        .galley_cache
        .get(&0)
        .expect("line 0 galley should be recached on re-enable")
        .segments[&0]
        .job
        .sections
        .iter()
        .map(|s| s.format.color)
        .collect();
    assert!(
        restored_colors.iter().any(|&c| c != palette.editor_text),
        "expected syntax colors after editing while disabled and re-enabling: {restored_colors:?}"
    );
}

#[test]
fn changing_text_color_gamma_invalidates_galley_cache_without_resetting_syntax_epoch() {
    let ctx = egui::Context::default();
    let id = Id::new("test_editor_text_gamma_cache");
    let path = Some(PathBuf::from("sample.rs"));
    let mappings = CompiledFiletypeMappings::default();
    let mut pane =
        EditorPane::new("sample.rs".into(), path.clone(), path, false, &mappings, ThemeId::Light);
    pane.set_buffer(
        TextBuffer::from_str_content("// comment\nfn main() { let x = 42; }\n"),
        None,
        &mappings,
    );

    let render = |pane: &mut EditorPane, palette: &Palette, syntax_highlight: bool| {
        let opts = EditorViewOptions {
            syntax_highlight,
            ..EditorViewOptions::default()
        };
        let _ = ctx.run(RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let rect = ui.available_rect_before_wrap();
                pane.show(
                    ui,
                    id,
                    &FontId::monospace(13.0),
                    0,
                    opts,
                    palette,
                    rect,
                    false,
                    true,
                    EditorContextMenuState::default(),
                    |_| RowDecoration::default(),
                );
            });
        });
    };

    let base_palette = Palette::for_theme(ThemeId::Light);
    let gamma_palette = base_palette.clone().with_text_color_gamma(0.55);

    render(&mut pane, &base_palette, true);
    let epoch_before = pane.syntax.epoch();
    let base_galley = Arc::clone(&pane.galley_cache.get(&0).unwrap().segments[&0]);
    let base_color = base_galley.job.sections[0].format.color;

    render(&mut pane, &gamma_palette, true);
    let gamma_galley = Arc::clone(&pane.galley_cache.get(&0).unwrap().segments[&0]);
    let gamma_color = gamma_galley.job.sections[0].format.color;

    assert_eq!(
        pane.syntax.epoch(),
        epoch_before,
        "text_color_gamma change must not invalidate SyntaxCache parser checkpoints"
    );
    assert!(
        !Arc::ptr_eq(&base_galley, &gamma_galley),
        "text_color_gamma change must invalidate EditorPane galley_cache"
    );
    assert!(
        gamma_color.r() < base_color.r(),
        "syntax text color must darken under gamma < 1.0 ({base_color:?} -> {gamma_color:?})"
    );

    // Plain text mode also invalidates and adopts the adjusted editor_text color.
    render(&mut pane, &base_palette, false);
    let plain_base = pane.galley_cache.get(&0).unwrap().segments[&0].job.sections[0].format.color;
    render(&mut pane, &gamma_palette, false);
    let plain_gamma = pane.galley_cache.get(&0).unwrap().segments[&0].job.sections[0].format.color;
    assert_eq!(plain_base, base_palette.editor_text);
    assert_eq!(plain_gamma, gamma_palette.editor_text);
    assert!(plain_gamma.r() < plain_base.r());
}

fn find_text_center_in_shapes(shapes: &[egui::epaint::ClippedShape], label: &str) -> Option<Pos2> {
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

fn pointer_click_input(pos: Pos2, button: PointerButton) -> RawInput {
    RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(500.0, 400.0))),
        events: vec![
            Event::PointerMoved(pos),
            Event::PointerButton {
                pos,
                button,
                pressed: true,
                modifiers: Modifiers::NONE,
            },
            Event::PointerButton {
                pos,
                button,
                pressed: false,
                modifiers: Modifiers::NONE,
            },
        ],
        ..Default::default()
    }
}

#[test]
fn context_menu_handles_copy_cut_paste_paths_and_read_only_gating() {
    let mappings = CompiledFiletypeMappings::default();

    // Path resolution covers absolute, relative, GitBlob syntax_hint, and absent panes.
    let mut rel_pane = EditorPane::new(
        "foo.rs".into(),
        Some(PathBuf::from("sub/../src/foo.rs")),
        None,
        false,
        &mappings,
        ThemeId::Dark,
    );
    let cwd = Path::new("/workspace/repo");
    assert_eq!(rel_pane.file_name_for_copy_with_cwd(Some(cwd)).as_deref(), Some("foo.rs"));
    assert_eq!(
        rel_pane.full_path_for_copy_with_cwd(Some(cwd)).as_deref(),
        Some("/workspace/repo/src/foo.rs")
    );

    let mut blob_pane = EditorPane::new("HEAD:bar.rs".into(), None, None, true, &mappings, ThemeId::Dark);
    assert_eq!(blob_pane.file_name_for_copy(), None);
    assert_eq!(blob_pane.full_path_for_copy(), None);
    blob_pane.set_syntax_hint(Some(PathBuf::from("/workspace/repo/src/bar.rs")));
    assert_eq!(blob_pane.file_name_for_copy().as_deref(), Some("bar.rs"));
    assert_eq!(
        blob_pane.full_path_for_copy().as_deref(),
        Some("/workspace/repo/src/bar.rs")
    );

    // End-to-end context menu interaction on an editable pane.
    let ctx = egui::Context::default();
    let id = Id::new("ctx_menu_pane");
    rel_pane.path = Some(PathBuf::from("/workspace/repo/src/foo.rs"));
    rel_pane.set_buffer(TextBuffer::from_str_content("hello world\n"), None, &mappings);
    rel_pane.anchor = Some(Pos { line: 0, col: 0 });
    rel_pane.cursor = Pos { line: 0, col: 5 };

    let run_frame = |pane: &mut EditorPane, raw: RawInput, menu_state: EditorContextMenuState| {
        let mut pane_out = None;
        let full = ctx.run(raw, |ctx| {
            let palette = Palette::dark();
            let font_id = FontId::monospace(13.0);
            CentralPanel::default().show(ctx, |ui| {
                let rect = Rect::from_min_size(Pos2::ZERO, vec2(450.0, 350.0));
                pane_out = Some(pane.show(
                    ui,
                    id,
                    &font_id,
                    0,
                    EditorViewOptions::default(),
                    &palette,
                    rect,
                    false,
                    true,
                    menu_state,
                    |_| RowDecoration::default(),
                ));
            });
        });
        (full, pane_out.unwrap())
    };

    let base_input = || RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(500.0, 400.0))),
        ..Default::default()
    };
    let menu_state = EditorContextMenuState {
        can_undo: true,
        can_redo: true,
    };
    let _ = run_frame(&mut rel_pane, base_input(), menu_state);

    // Right-click opens context menu without clearing the selection, and blocks typing.
    let (full, out) = run_frame(
        &mut rel_pane,
        pointer_click_input(Pos2::new(100.0, 40.0), PointerButton::Secondary),
        menu_state,
    );
    assert!(out.context_menu_open);
    assert!(out.focused);
    assert_eq!(rel_pane.selection(), Some((Pos { line: 0, col: 0 }, Pos { line: 0, col: 5 })));

    // Typing while the context menu is open must not alter the buffer.
    let mut typed = base_input();
    typed.events.push(Event::Text("Z".into()));
    let (full_menu, out_menu) = run_frame(&mut rel_pane, typed, menu_state);
    assert!(out_menu.context_menu_open);
    assert_eq!(rel_pane.buf.rope().to_string(), "hello world\n");

    // All 7 expected menu labels are rendered in order (Undo..Copy File Full Path).
    let mut last_y = -1.0_f32;
    for label in [
        "Undo",
        "Redo",
        "Cut",
        "Copy",
        "Paste",
        "Copy File Name",
        "Copy File Full Path",
    ] {
        let pos = find_text_center_in_shapes(&full_menu.shapes, label)
            .unwrap_or_else(|| panic!("menu item '{label}' should be visible"));
        assert!(pos.y > last_y, "menu item '{label}' should appear below previous item");
        last_y = pos.y;
    }
    let _ = full;

    // Click "Copy": copies selected text without modifying buffer.
    let copy_pos = find_text_center_in_shapes(&full_menu.shapes, "Copy").unwrap();
    let (full_copy, out_copy) = run_frame(
        &mut rel_pane,
        pointer_click_input(copy_pos, PointerButton::Primary),
        menu_state,
    );
    assert!(!out_copy.context_menu_open);
    assert!(!out_copy.edited);
    assert!(full_copy
        .platform_output
        .commands
        .iter()
        .any(|c| matches!(c, egui::OutputCommand::CopyText(s) if s == "hello")));

    // Re-open menu and click "Cut": copies selection and deletes it.
    let (full_open, _) = run_frame(
        &mut rel_pane,
        pointer_click_input(Pos2::new(100.0, 40.0), PointerButton::Secondary),
        menu_state,
    );
    let cut_pos = find_text_center_in_shapes(&full_open.shapes, "Cut").unwrap();
    let (full_cut, out_cut) = run_frame(
        &mut rel_pane,
        pointer_click_input(cut_pos, PointerButton::Primary),
        menu_state,
    );
    assert!(out_cut.edited);
    assert_eq!(rel_pane.buf.rope().to_string(), " world\n");
    assert!(full_cut
        .platform_output
        .commands
        .iter()
        .any(|c| matches!(c, egui::OutputCommand::CopyText(s) if s == "hello")));

    // Re-open menu and click "Paste" using a realistic 2-frame press/release click:
    // verifies focus restoration, RequestPaste emission, and delayed Event::Paste delivery.
    let (full_open, _) = run_frame(
        &mut rel_pane,
        pointer_click_input(Pos2::new(100.0, 40.0), PointerButton::Secondary),
        menu_state,
    );
    let paste_pos = find_text_center_in_shapes(&full_open.shapes, "Paste").unwrap();
    let mut paste_press = base_input();
    paste_press.events.push(Event::PointerMoved(paste_pos));
    paste_press.events.push(Event::PointerButton {
        pos: paste_pos,
        button: PointerButton::Primary,
        pressed: true,
        modifiers: Modifiers::NONE,
    });
    let _ = run_frame(&mut rel_pane, paste_press, menu_state);
    let mut paste_release = base_input();
    paste_release.events.push(Event::PointerMoved(paste_pos));
    paste_release.events.push(Event::PointerButton {
        pos: paste_pos,
        button: PointerButton::Primary,
        pressed: false,
        modifiers: Modifiers::NONE,
    });
    let (full_paste, out_paste_click) = run_frame(&mut rel_pane, paste_release, menu_state);
    assert!(out_paste_click.focused);
    let requested_paste = full_paste
        .viewport_output
        .values()
        .any(|vo| vo.commands.iter().any(|c| matches!(c, ViewportCommand::RequestPaste)));
    assert!(requested_paste, "Paste menu item should emit ViewportCommand::RequestPaste");
    assert!(rel_pane.pending_paste_frames > 0);
    // Simulate eframe's 1-frame delay before Event::Paste arrives.
    let _ = run_frame(&mut rel_pane, base_input(), menu_state);
    assert!(rel_pane.pending_paste_frames > 0);
    let mut paste_event = base_input();
    paste_event.events.push(Event::Paste("HELLO".into()));
    let (_, out_pasted) = run_frame(&mut rel_pane, paste_event, menu_state);
    assert!(out_pasted.edited);
    assert_eq!(rel_pane.pending_paste_frames, 0);
    assert_eq!(rel_pane.buf.rope().to_string(), "HELLO world\n");

    // Pressing Escape to dismiss the context menu restores focus to the pane and consumes Escape.
    let _ = run_frame(
        &mut rel_pane,
        pointer_click_input(Pos2::new(100.0, 40.0), PointerButton::Secondary),
        menu_state,
    );
    let mut esc_input = base_input();
    esc_input.events.push(Event::Key {
        key: Key::Escape,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::NONE,
    });
    let (_, out_esc) = run_frame(&mut rel_pane, esc_input, menu_state);
    assert!(!out_esc.context_menu_open);
    assert!(out_esc.focused, "Escape dismissing context menu must keep pane focused");
    assert!(
        !ctx.input(|i| i.key_pressed(Key::Escape)),
        "Escape dismissing context menu must be consumed so modals/dialogs behind it stay open"
    );

    // Disabling the UI (e.g. a modal opening) closes any open context menu cleanly.
    let (_, out_before_modal) = run_frame(
        &mut rel_pane,
        pointer_click_input(Pos2::new(100.0, 40.0), PointerButton::Secondary),
        menu_state,
    );
    assert!(out_before_modal.context_menu_open);
    let mut modal_closed_menu = false;
    let _ = ctx.run(base_input(), |ctx| {
        let palette = Palette::dark();
        let font_id = FontId::monospace(13.0);
        CentralPanel::default().show(ctx, |ui| {
            ui.add_enabled_ui(false, |ui| {
                let rect = Rect::from_min_size(Pos2::ZERO, vec2(450.0, 350.0));
                let out = rel_pane.show(
                    ui,
                    id,
                    &font_id,
                    0,
                    EditorViewOptions::default(),
                    &palette,
                    rect,
                    false,
                    true,
                    menu_state,
                    |_| RowDecoration::default(),
                );
                modal_closed_menu = !out.context_menu_open;
            });
        });
    });
    assert!(modal_closed_menu, "disabling UI must close any open editor context menu");
    let (_, out_after_modal) = run_frame(&mut rel_pane, base_input(), menu_state);
    assert!(
        !out_after_modal.context_menu_open,
        "context menu must not reopen after UI is re-enabled"
    );

    // Re-open menu and click "Copy File Name" and "Copy File Full Path".
    let (full_open, _) = run_frame(
        &mut rel_pane,
        pointer_click_input(Pos2::new(100.0, 40.0), PointerButton::Secondary),
        menu_state,
    );
    let name_pos = find_text_center_in_shapes(&full_open.shapes, "Copy File Name").unwrap();
    let (full_name, out_name) = run_frame(
        &mut rel_pane,
        pointer_click_input(name_pos, PointerButton::Primary),
        menu_state,
    );
    assert_eq!(
        out_name.context_action,
        Some(EditorContextAction::CopiedFileName("foo.rs".into()))
    );
    assert!(full_name
        .platform_output
        .commands
        .iter()
        .any(|c| matches!(c, egui::OutputCommand::CopyText(s) if s == "foo.rs")));

    let (full_open, _) = run_frame(
        &mut rel_pane,
        pointer_click_input(Pos2::new(100.0, 40.0), PointerButton::Secondary),
        menu_state,
    );
    let path_pos = find_text_center_in_shapes(&full_open.shapes, "Copy File Full Path").unwrap();
    let (full_path, out_path) = run_frame(
        &mut rel_pane,
        pointer_click_input(path_pos, PointerButton::Primary),
        menu_state,
    );
    assert_eq!(
        out_path.context_action,
        Some(EditorContextAction::CopiedFullPath("/workspace/repo/src/foo.rs".into()))
    );
    assert!(full_path
        .platform_output
        .commands
        .iter()
        .any(|c| matches!(c, egui::OutputCommand::CopyText(s) if s == "/workspace/repo/src/foo.rs")));

    // Read-only pane disables Cut and Paste while still allowing Copy.
    rel_pane.read_only = true;
    rel_pane.anchor = Some(Pos { line: 0, col: 0 });
    rel_pane.cursor = Pos { line: 0, col: 5 };
    let (full_open, _) = run_frame(
        &mut rel_pane,
        pointer_click_input(Pos2::new(100.0, 40.0), PointerButton::Secondary),
        menu_state,
    );
    let ro_cut_pos = find_text_center_in_shapes(&full_open.shapes, "Cut").unwrap();
    let (_, out_ro_cut) = run_frame(
        &mut rel_pane,
        pointer_click_input(ro_cut_pos, PointerButton::Primary),
        menu_state,
    );
    assert!(!out_ro_cut.edited);
    assert_eq!(rel_pane.buf.rope().to_string(), "HELLO world\n");

    let (full_open, _) = run_frame(
        &mut rel_pane,
        pointer_click_input(Pos2::new(100.0, 40.0), PointerButton::Secondary),
        menu_state,
    );
    let ro_paste_pos = find_text_center_in_shapes(&full_open.shapes, "Paste").unwrap();
    let (full_ro_paste, _) = run_frame(
        &mut rel_pane,
        pointer_click_input(ro_paste_pos, PointerButton::Primary),
        menu_state,
    );
    assert!(
        !full_ro_paste
            .viewport_output
            .values()
            .any(|vo| vo.commands.iter().any(|c| matches!(c, ViewportCommand::RequestPaste))),
        "Paste must be disabled on read-only panes"
    );

    let (full_open, _) = run_frame(
        &mut rel_pane,
        pointer_click_input(Pos2::new(100.0, 40.0), PointerButton::Secondary),
        menu_state,
    );
    let ro_copy_pos = find_text_center_in_shapes(&full_open.shapes, "Copy").unwrap();
    let (full_ro_copy, _) = run_frame(
        &mut rel_pane,
        pointer_click_input(ro_copy_pos, PointerButton::Primary),
        menu_state,
    );
    assert!(full_ro_copy
        .platform_output
        .commands
        .iter()
        .any(|c| matches!(c, egui::OutputCommand::CopyText(s) if s == "HELLO")));

    // F10 opens the context menu on a focused read-only pane, skips disabled items
    // (Undo/Redo/Cut/Paste, leaving [0: Copy, 1: Copy File Name, 2: Copy File Full Path]),
    // navigates with ArrowDown, activates with Enter, and keeps the pane focused.
    let ro_menu_state = EditorContextMenuState::default();
    let key_ev = |key: Key| {
        let mut inp = base_input();
        inp.events.push(Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        });
        inp
    };
    let (_, out_f10) = run_frame(&mut rel_pane, key_ev(Key::F10), ro_menu_state);
    assert!(out_f10.context_menu_open);
    let (_, out_down) = run_frame(&mut rel_pane, key_ev(Key::ArrowDown), ro_menu_state);
    assert!(out_down.context_menu_open);
    let (full_enter, out_enter) = run_frame(&mut rel_pane, key_ev(Key::Enter), ro_menu_state);
    assert!(!out_enter.context_menu_open);
    assert!(out_enter.focused);
    assert!(full_enter
        .platform_output
        .commands
        .iter()
        .any(|c| matches!(c, egui::OutputCommand::CopyText(s) if s == "foo.rs")));

    // Pressing F10 while menu is open closes it and keeps the pane focused.
    let (_, out_open) = run_frame(&mut rel_pane, key_ev(Key::F10), ro_menu_state);
    assert!(out_open.context_menu_open);
    let (_, out_toggle_close) = run_frame(&mut rel_pane, key_ev(Key::F10), ro_menu_state);
    assert!(!out_toggle_close.context_menu_open);
    assert!(out_toggle_close.focused);

    // F10 is ignored during active IME preedit or same-frame IME Commit (e.g. Japanese F10
    // half-width conversion) and commits the text into the buffer instead of opening a menu.
    rel_pane.read_only = false;
    rel_pane.ime_preedit = Some("かな".into());
    let (_, out_ime) = run_frame(&mut rel_pane, key_ev(Key::F10), menu_state);
    assert!(
        !out_ime.context_menu_open,
        "F10 must not open context menu while IME preedit is active"
    );

    rel_pane.ime_preedit = None;
    rel_pane.move_cursor_to_pos(0, 0);
    let mut commit_with_f10 = key_ev(Key::F10);
    commit_with_f10
        .events
        .push(Event::Ime(egui::ImeEvent::Commit("XYZ".into())));
    let (_, out_commit) = run_frame(&mut rel_pane, commit_with_f10, menu_state);
    assert!(
        !out_commit.context_menu_open,
        "F10 paired with ImeEvent::Commit must not open context menu"
    );
    assert!(rel_pane.buf.rope().to_string().starts_with("XYZ"));

    // Closing the context menu via F10 preserves the editor's arrow/Tab focus lock immediately
    // on the next frame even when sibling focusable buttons are rendered in the same panel.
    let run_with_sibling = |pane: &mut EditorPane, raw: RawInput| {
        let mut out: Option<PaneRenderOutput> = None;
        let _ = ctx.run(raw, |ctx| {
            let palette = Palette::dark();
            let font_id = FontId::monospace(13.0);
            CentralPanel::default().show(ctx, |ui| {
                let _ = ui.button("Top Sibling");
                let rect = Rect::from_min_size(Pos2::new(0.0, 30.0), vec2(450.0, 300.0));
                out = Some(pane.show(
                    ui,
                    id,
                    &font_id,
                    0,
                    EditorViewOptions::default(),
                    &palette,
                    rect,
                    false,
                    true,
                    menu_state,
                    |_| RowDecoration::default(),
                ));
                let _ = ui.button("Bottom Sibling");
            });
        });
        out.unwrap()
    };
    let _ = run_with_sibling(&mut rel_pane, base_input());
    let out_open = run_with_sibling(&mut rel_pane, key_ev(Key::F10));
    assert!(out_open.context_menu_open);
    let out_close = run_with_sibling(&mut rel_pane, key_ev(Key::F10));
    assert!(!out_close.context_menu_open);
    assert!(out_close.focused);
    let out_after_tab = run_with_sibling(&mut rel_pane, key_ev(Key::Tab));
    assert!(
        out_after_tab.focused,
        "Tab immediately after closing context menu must stay in the editor instead of moving focus to sibling buttons"
    );
    assert!(out_after_tab.edited);
}

#[test]
fn replace_content_is_undoable_normalizes_eols_and_updates_wrap_layout() {
    let mappings = CompiledFiletypeMappings::default();
    let mut pane = EditorPane::new("msg".into(), None, None, false, &mappings, ThemeId::Dark);
    pane.set_buffer(
        TextBuffer::from_str_content("first line\nsecond line\n"),
        None,
        &mappings,
    );
    pane.sync_wrap_layout(EditorViewOptions {
        wrap_lines: true,
        wrap_width: 10,
        ..EditorViewOptions::default()
    });
    pane.move_cursor_to_pos(1, 6);

    // Identical text (even with CRLF normalized to LF) is a no-op and adds no undo entry.
    assert!(!pane.replace_content("first line\r\nsecond line\r\n"));
    assert!(!pane.buf.can_undo());

    // Replacing with shorter CRLF content normalizes EOLs, clamps cursor, updates wrap layout,
    // and preserves the clamped cursor position on redo.
    assert!(pane.replace_content("updated\r\n"));
    assert_eq!(pane.buf.rope().to_string(), "updated\n");
    assert!(pane.buf.can_undo());
    // `"updated\n"` has line 0 ("updated") and empty line 1, so (1, 6) clamps to (1, 0).
    let expected_clamped = Pos { line: 1, col: 0 };
    assert_eq!(pane.cursor, expected_clamped);
    assert_eq!(pane.total_visual_rows(), 2);

    assert!(pane.undo());
    assert_eq!(pane.buf.rope().to_string(), "first line\nsecond line\n");
    assert_eq!(pane.cursor, Pos { line: 1, col: 6 });

    assert!(pane.redo());
    assert_eq!(pane.buf.rope().to_string(), "updated\n");
    assert_eq!(pane.cursor, expected_clamped);

    // Replacing with a long line recomputes wrapped visual row count immediately.
    assert!(pane.replace_content("0123456789012345678901234\n"));
    assert!(pane.total_visual_rows() >= 3);

    // Read-only panes refuse content replacement.
    pane.read_only = true;
    assert!(!pane.replace_content("blocked\n"));
    assert_eq!(pane.buf.rope().to_string(), "0123456789012345678901234\n");
}

#[test]
fn tab_shift_tab_adjusts_indent_and_alt_w_selects_current_word() {
    let mappings = CompiledFiletypeMappings::default();
    let mut pane = EditorPane::new("edit".into(), None, None, false, &mappings, ThemeId::Dark);
    pane.set_buffer(
        TextBuffer::from_str_content("first_word second\nthird_line\n"),
        None,
        &mappings,
    );
    let ctx = egui::Context::default();
    let palette = Palette::for_theme(ThemeId::Dark);
    let font = FontId::monospace(13.0);
    let pane_id = Id::new("indent_word_test_pane");
    let space_opts = EditorViewOptions {
        tab_width: 4,
        insert_spaces_for_tabs: true,
        ..EditorViewOptions::default()
    };
    let tab_opts = EditorViewOptions {
        tab_width: 4,
        insert_spaces_for_tabs: false,
        ..EditorViewOptions::default()
    };

    let run_pane = |pane: &mut EditorPane,
                    opts: EditorViewOptions,
                    events: Vec<Event>,
                    focus: bool| {
        let mut edited = false;
        let rect = Rect::from_min_size(Pos2::ZERO, vec2(400.0, 200.0));
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(rect),
                events,
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let out = pane.show(
                        ui,
                        pane_id,
                        &font,
                        0,
                        opts,
                        &palette,
                        rect,
                        focus,
                        true,
                        EditorContextMenuState::default(),
                        |_| RowDecoration::default(),
                    );
                    edited = out.edited;
                });
            },
        );
        edited
    };
    let selected_text = |pane: &EditorPane| -> Option<String> {
        let (a, b) = pane.selection()?;
        let s = pane.buf.pos_to_char(a);
        let e = pane.buf.pos_to_char(b);
        Some(pane.buf.rope().slice(s..e).to_string())
    };

    // Focus the pane.
    let _ = run_pane(&mut pane, space_opts, vec![], true);
    let _ = run_pane(&mut pane, space_opts, vec![], false);

    // Alt+W with companion Text("w") selects `first_word` without mutating text.
    pane.move_cursor_to_pos(0, 3);
    let edited = run_pane(
        &mut pane,
        space_opts,
        vec![
            Event::Key {
                key: Key::W,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::ALT,
            },
            Event::Text("w".into()),
        ],
        false,
    );
    assert!(!edited);
    assert_eq!(selected_text(&pane).as_deref(), Some("first_word"));
    assert_eq!(pane.buf.rope().to_string(), "first_word second\nthird_line\n");

    // Tab with an active selection indents the selected line using spaces (tab_width = 4).
    let tab_evt = |shift: bool| Event::Key {
        key: Key::Tab,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: if shift { Modifiers::SHIFT } else { Modifiers::NONE },
    };
    assert!(run_pane(&mut pane, space_opts, vec![tab_evt(false)], false));
    assert_eq!(
        pane.buf.rope().to_string(),
        "    first_word second\nthird_line\n"
    );
    assert_eq!(selected_text(&pane).as_deref(), Some("    first_word"));

    // Shift+Tab unindents the selected line back to column 0.
    assert!(run_pane(&mut pane, space_opts, vec![tab_evt(true)], false));
    assert_eq!(pane.buf.rope().to_string(), "first_word second\nthird_line\n");

    // Select across both lines, indent with tabs when insert_spaces_for_tabs == false,
    // then unindent with Shift+Tab.
    pane.anchor = Some(Pos { line: 0, col: 0 });
    pane.cursor = Pos { line: 1, col: 5 };
    assert!(run_pane(&mut pane, tab_opts, vec![tab_evt(false)], false));
    assert_eq!(
        pane.buf.rope().to_string(),
        "\tfirst_word second\n\tthird_line\n"
    );
    // Clear selection and Shift+Tab on line 1 unindents the current line even without a selection.
    pane.anchor = None;
    pane.cursor = Pos { line: 1, col: 3 };
    assert!(run_pane(&mut pane, tab_opts, vec![tab_evt(true)], false));
    assert_eq!(pane.buf.rope().to_string(), "\tfirst_word second\nthird_line\n");
    assert_eq!(pane.cursor, Pos { line: 1, col: 2 });

    // Alt+W also works in a read-only pane.
    pane.read_only = true;
    pane.anchor = None;
    pane.move_cursor_to_pos(1, 10);
    let _ = run_pane(
        &mut pane,
        space_opts,
        vec![Event::Key {
            key: Key::W,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::ALT,
        }],
        false,
    );
    assert_eq!(selected_text(&pane).as_deref(), Some("third_line"));
}

#[test]
fn ime_output_preedit_and_commit_work_for_editable_focused_pane() {
    let ctx = egui::Context::default();
    let mappings = CompiledFiletypeMappings::default();
    let palette = Palette::for_theme(ThemeId::Dark);
    let font_id = FontId::monospace(13.0);
    let opts = EditorViewOptions::default();

    let mut pane = EditorPane::new("ime".into(), None, None, false, &mappings, ThemeId::Dark);
    pane.set_buffer(TextBuffer::from_str_content("hello "), None, &mappings);
    pane.move_cursor_to_pos(0, 6);

    let run_frame = |pane: &mut EditorPane, events: Vec<Event>, request_focus: bool| {
        let mut edited = false;
        let out = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(400.0, 200.0))),
                events,
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let pane_out = pane.show(
                        ui,
                        Id::new("ime_test_pane"),
                        &font_id,
                        0,
                        opts,
                        &palette,
                        ui.available_rect_before_wrap(),
                        request_focus,
                        true,
                        EditorContextMenuState::default(),
                        |_| RowDecoration::default(),
                    );
                    edited = pane_out.edited;
                });
            },
        );
        (edited, out.platform_output.ime)
    };

    // Focus the pane: IME output is published immediately for editable panes.
    let (_, ime_on_focus) = run_frame(&mut pane, vec![], true);
    assert!(ime_on_focus.is_some(), "focused editable pane must emit IMEOutput");
    // Stabilize focus lock filter on the next frame.
    let (_, ime_steady) = run_frame(&mut pane, vec![], false);
    assert!(ime_steady.is_some());

    // Preedit updates transient composition without mutating the buffer.
    let (edited_pre, ime_pre) = run_frame(
        &mut pane,
        vec![Event::Ime(egui::ImeEvent::Preedit("にほん".into()))],
        false,
    );
    assert!(!edited_pre);
    assert!(ime_pre.is_some());
    assert_eq!(pane.ime_preedit.as_deref(), Some("にほん"));
    assert_eq!(pane.buf.rope().to_string(), "hello ");

    // Commit inserts composed text cleanly and clears preedit.
    let (edited_commit, _) = run_frame(
        &mut pane,
        vec![Event::Ime(egui::ImeEvent::Commit("日本".into()))],
        false,
    );
    assert!(edited_commit);
    assert_eq!(pane.ime_preedit, None);
    assert_eq!(pane.buf.rope().to_string(), "hello 日本");

    // Disabled clears active preedit.
    let _ = run_frame(
        &mut pane,
        vec![Event::Ime(egui::ImeEvent::Preedit("かな".into()))],
        false,
    );
    assert_eq!(pane.ime_preedit.as_deref(), Some("かな"));
    let _ = run_frame(&mut pane, vec![Event::Ime(egui::ImeEvent::Disabled)], false);
    assert_eq!(pane.ime_preedit, None);

    // Undo clears active preedit.
    let _ = run_frame(
        &mut pane,
        vec![Event::Ime(egui::ImeEvent::Preedit("てすと".into()))],
        false,
    );
    assert_eq!(pane.ime_preedit.as_deref(), Some("てすと"));
    assert!(pane.undo());
    assert_eq!(pane.ime_preedit, None);

    // Pointer click inside the pane clears active preedit.
    let _ = run_frame(
        &mut pane,
        vec![Event::Ime(egui::ImeEvent::Preedit("くりっく".into()))],
        false,
    );
    assert_eq!(pane.ime_preedit.as_deref(), Some("くりっく"));
    let _ = run_frame(
        &mut pane,
        vec![Event::PointerButton {
            pos: Pos2::new(60.0, 10.0),
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: Modifiers::NONE,
        }],
        false,
    );
    assert_eq!(pane.ime_preedit, None);

    // Losing focus (blur) clears active preedit and stops emitting IMEOutput.
    let _ = run_frame(
        &mut pane,
        vec![Event::Ime(egui::ImeEvent::Preedit("ぼかし".into()))],
        false,
    );
    assert_eq!(pane.ime_preedit.as_deref(), Some("ぼかし"));
    ctx.memory_mut(|m| {
        if let Some(id) = m.focused() {
            m.surrender_focus(id);
        }
    });
    let (_, ime_blurred) = run_frame(&mut pane, vec![], false);
    assert!(ime_blurred.is_none());
    assert_eq!(pane.ime_preedit, None);

    // Read-only panes do not advertise IMEOutput.
    pane.read_only = true;
    let (_, ime_ro) = run_frame(&mut pane, vec![], true);
    assert!(ime_ro.is_none());
}

#[test]
fn ime_output_rect_tracks_caret_and_preedit_span_instead_of_pane_clip() {
    let ctx = egui::Context::default();
    let mappings = CompiledFiletypeMappings::default();
    let palette = Palette::for_theme(ThemeId::Dark);
    let font_id = FontId::monospace(13.0);
    let opts = EditorViewOptions::default();

    let mut pane = EditorPane::new("ime_rect".into(), None, None, false, &mappings, ThemeId::Dark);
    pane.set_buffer(
        TextBuffer::from_str_content("line 0\nline 1\nhello world\n"),
        None,
        &mappings,
    );
    pane.move_cursor_to_pos(2, 6);

    let run_frame = |pane: &mut EditorPane, events: Vec<Event>, request_focus: bool| {
        let mut pane_out = None;
        let out = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(400.0, 200.0))),
                events,
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    pane_out = Some(pane.show(
                        ui,
                        Id::new("ime_rect_pane"),
                        &font_id,
                        0,
                        opts,
                        &palette,
                        ui.available_rect_before_wrap(),
                        request_focus,
                        true,
                        EditorContextMenuState::default(),
                        |_| RowDecoration::default(),
                    ));
                });
            },
        );
        (pane_out.unwrap(), out.platform_output.ime)
    };

    let _ = run_frame(&mut pane, vec![], true);
    let (po, ime_idle) = run_frame(&mut pane, vec![], false);
    let ime_idle = ime_idle.expect("focused editable pane must emit IMEOutput");
    assert_eq!(
        ime_idle.rect, ime_idle.cursor_rect,
        "IMEOutput::rect must match caret rect for egui-winit set_ime_cursor_area"
    );
    assert!(
        ime_idle.rect.min.x > po.viewport_rect.left() + TEXT_LEFT_PAD + 10.0,
        "IME rect x ({}) should be at col 6, not pane left ({})",
        ime_idle.rect.min.x,
        po.viewport_rect.left()
    );
    assert!(
        ime_idle.rect.min.y >= po.viewport_rect.top() + po.row_height * 1.5,
        "IME rect y ({}) should be on line 2, not pane top ({})",
        ime_idle.rect.min.y,
        po.viewport_rect.top()
    );
    assert!(
        ime_idle.rect.height() <= po.row_height + 1.0,
        "IME rect height ({}) should be single row height ({}), not full pane ({})",
        ime_idle.rect.height(),
        po.row_height,
        po.viewport_rect.height()
    );
    assert!(ime_idle.rect.width() <= 4.0);

    // During preedit, `min` stays horizontally anchored at the preedit start while width grows.
    let (_, ime_pre1) = run_frame(
        &mut pane,
        vec![Event::Ime(egui::ImeEvent::Preedit("にほん".into()))],
        false,
    );
    let ime_pre1 = ime_pre1.expect("preedit must emit IMEOutput");
    assert_eq!(ime_pre1.rect, ime_pre1.cursor_rect);
    assert!(
        (ime_pre1.rect.min.x - ime_idle.rect.min.x).abs() < 0.5
            && (ime_pre1.rect.min.y - ime_idle.rect.min.y).abs() < 0.5,
        "preedit anchor {:?} should stay at caret start {:?}",
        ime_pre1.rect.min,
        ime_idle.rect.min
    );
    assert!(ime_pre1.rect.width() > 10.0);

    let (_, ime_pre2) = run_frame(
        &mut pane,
        vec![Event::Ime(egui::ImeEvent::Preedit("にほんご".into()))],
        false,
    );
    let ime_pre2 = ime_pre2.expect("updated preedit must emit IMEOutput");
    assert!(
        (ime_pre2.rect.min.x - ime_pre1.rect.min.x).abs() < 0.5,
        "candidate window anchor must not jump horizontally as preedit grows"
    );
    assert!(ime_pre2.rect.width() > ime_pre1.rect.width());

    // Scrolling the cursor far off-screen falls back to a valid clamped rect inside the viewport.
    let mut long_text = String::new();
    for i in 0..80 {
        long_text.push_str(&format!("line {i}\n"));
    }
    pane.set_buffer(TextBuffer::from_str_content(&long_text), None, &mappings);
    pane.move_cursor_to_pos(0, 2);
    let _ = run_frame(&mut pane, vec![], false);
    pane.set_scroll_y(1000.0);
    let (po_off, ime_off) = run_frame(&mut pane, vec![], false);
    let ime_off = ime_off.expect("focused editable pane must still emit IMEOutput when scrolled away");
    assert_eq!(ime_off.rect, ime_off.cursor_rect);
    assert!(ime_off.rect.is_positive());
    assert!(po_off.viewport_rect.contains_rect(ime_off.rect));
}

#[test]
fn ime_preedit_suppresses_leaked_keys_and_preserves_focus_on_escape() {
    let ctx = egui::Context::default();
    let mappings = CompiledFiletypeMappings::default();
    let palette = Palette::for_theme(ThemeId::Dark);
    let font_id = FontId::monospace(13.0);
    let opts = EditorViewOptions::default();

    let mut pane = EditorPane::new("ime_keys".into(), None, None, false, &mappings, ThemeId::Dark);
    pane.set_buffer(TextBuffer::from_str_content("hello world"), None, &mappings);
    pane.move_cursor_to_pos(0, 6);

    let key_ev = |key: Key, modifiers: Modifiers, repeat: bool| Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat,
        modifiers,
    };

    let run_frame = |pane: &mut EditorPane, events: Vec<Event>, request_focus: bool| {
        let mut pane_out = None;
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(400.0, 200.0))),
                events,
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    pane_out = Some(pane.show(
                        ui,
                        Id::new("ime_keys_pane"),
                        &font_id,
                        0,
                        opts,
                        &palette,
                        ui.available_rect_before_wrap(),
                        request_focus,
                        true,
                        EditorContextMenuState::default(),
                        |_| RowDecoration::default(),
                    ));
                });
            },
        );
        pane_out.unwrap()
    };

    let _ = run_frame(&mut pane, vec![], true);
    let _ = run_frame(&mut pane, vec![], false);

    // First-frame preedit suppresses leaked keys, companion Text before or after Preedit, and Alt+W.
    let po = run_frame(
        &mut pane,
        vec![
            key_ev(Key::W, Modifiers::ALT, false),
            key_ev(Key::Backspace, Modifiers::NONE, false),
            Event::Text("n".into()),
            Event::Ime(egui::ImeEvent::Preedit("にほん".into())),
            Event::Text("i".into()),
        ],
        false,
    );
    assert!(!po.edited);
    assert!(pane.has_ime_preedit());
    assert_eq!(pane.buf.rope().to_string(), "hello world");
    assert_eq!(pane.cursor, Pos { line: 0, col: 6 });
    assert_eq!(pane.selection(), None);

    // Leaked editing/navigation/shortcut keys during active preedit must not mutate buffer or cursor.
    let po = run_frame(
        &mut pane,
        vec![
            key_ev(Key::Backspace, Modifiers::NONE, false),
            key_ev(Key::Delete, Modifiers::NONE, false),
            key_ev(Key::ArrowLeft, Modifiers::NONE, false),
            key_ev(Key::ArrowRight, Modifiers::NONE, false),
            key_ev(Key::Home, Modifiers::NONE, false),
            key_ev(Key::End, Modifiers::NONE, false),
            key_ev(Key::Enter, Modifiers::NONE, false),
            key_ev(Key::Tab, Modifiers::NONE, false),
            key_ev(Key::A, Modifiers::COMMAND, false),
            key_ev(Key::W, Modifiers::ALT, false),
            key_ev(Key::Backspace, Modifiers::NONE, true),
        ],
        false,
    );
    assert!(!po.edited);
    assert_eq!(pane.buf.rope().to_string(), "hello world");
    assert_eq!(pane.cursor, Pos { line: 0, col: 6 });
    assert_eq!(pane.selection(), None);
    assert_eq!(pane.ime_preedit.as_deref(), Some("にほん"));

    // Escape during active preedit must keep keyboard focus locked to the pane.
    let po = run_frame(&mut pane, vec![key_ev(Key::Escape, Modifiers::NONE, false)], false);
    assert!(po.focused, "Escape while preedit is active must not unfocus EditorPane");
    assert_eq!(pane.ime_preedit.as_deref(), Some("にほん"));

    // Control-only preedit (e.g. "\n") is sanitized to empty and clears active preedit;
    // mixed preedit strips embedded newlines so layout remains single-row.
    let _ = run_frame(
        &mut pane,
        vec![Event::Ime(egui::ImeEvent::Preedit("あ\nい".into()))],
        false,
    );
    assert_eq!(pane.ime_preedit.as_deref(), Some("あい"));
    let _ = run_frame(
        &mut pane,
        vec![Event::Ime(egui::ImeEvent::Preedit("\n".into()))],
        false,
    );
    assert!(!pane.has_ime_preedit());

    // Backspacing the last preedit char sends Backspace, companion Text, and empty Preedit:
    // preedit clears, but committed buffer text before the caret is untouched.
    let _ = run_frame(
        &mut pane,
        vec![Event::Ime(egui::ImeEvent::Preedit("ん".into()))],
        false,
    );
    let po = run_frame(
        &mut pane,
        vec![
            key_ev(Key::Backspace, Modifiers::NONE, false),
            Event::Text(" ".into()),
            Event::Ime(egui::ImeEvent::Preedit(String::new())),
        ],
        false,
    );
    assert!(!po.edited);
    assert!(!pane.has_ime_preedit());
    assert_eq!(pane.buf.rope().to_string(), "hello world");
    assert_eq!(pane.cursor, Pos { line: 0, col: 6 });

    // Committing with a leaked Enter or Space Text in the same frame must not insert stray chars.
    let _ = run_frame(
        &mut pane,
        vec![Event::Ime(egui::ImeEvent::Preedit("日本".into()))],
        false,
    );
    let po = run_frame(
        &mut pane,
        vec![
            Event::Ime(egui::ImeEvent::Commit("日本".into())),
            key_ev(Key::Enter, Modifiers::NONE, false),
            Event::Text(" ".into()),
        ],
        false,
    );
    assert!(po.edited);
    assert!(!pane.has_ime_preedit());
    assert_eq!(pane.buf.rope().to_string(), "hello 日本world");

    // Direct Ime::Commit without prior preedit also suppresses leaked companion Key/Text.
    let po = run_frame(
        &mut pane,
        vec![
            Event::Ime(egui::ImeEvent::Commit("。".into())),
            key_ev(Key::Enter, Modifiers::NONE, false),
            Event::Text(".".into()),
        ],
        false,
    );
    assert!(po.edited);
    assert_eq!(pane.buf.rope().to_string(), "hello 日本。world");

    // Plain Event::Text on a frame without IME events recovers from a stale preedit and inserts.
    let _ = run_frame(
        &mut pane,
        vec![Event::Ime(egui::ImeEvent::Preedit("かな".into()))],
        false,
    );
    let po = run_frame(&mut pane, vec![Event::Text("!".into())], false);
    assert!(po.edited);
    assert!(!pane.has_ime_preedit());
    assert_eq!(pane.buf.rope().to_string(), "hello 日本。!world");

    // Once preedit is inactive, Enter works normally on the next frame.
    let po = run_frame(&mut pane, vec![key_ev(Key::Enter, Modifiers::NONE, false)], false);
    assert!(po.edited);
    assert_eq!(pane.buf.rope().to_string(), "hello 日本。!\nworld");

    // Read-only panes ignore Ime::Preedit and keep arrow navigation working.
    pane.read_only = true;
    pane.move_cursor_to_pos(0, 5);
    let _ = run_frame(
        &mut pane,
        vec![
            Event::Ime(egui::ImeEvent::Preedit("にほん".into())),
            key_ev(Key::ArrowLeft, Modifiers::NONE, false),
        ],
        false,
    );
    assert!(!pane.has_ime_preedit());
    assert_eq!(pane.cursor, Pos { line: 0, col: 4 });
}

#[test]
fn splice_preedit_into_layout_job_shifts_suffix_and_preserves_styles() {
    let palette = Palette::for_theme(ThemeId::Dark);
    let font_id = FontId::monospace(13.0);
    let raw = "alpha 日本 beta";
    let syntax_spans = vec![
        (0..6, Color32::RED),
        (6..12, Color32::GREEN),
        (12..17, Color32::BLUE),
    ];
    let inline_spans = vec![(6..17, Color32::YELLOW)];
    let (jobs, _, _) = build_line_layout_jobs(
        raw,
        &syntax_spans,
        &inline_spans,
        None,
        &font_id,
        &palette,
        None,
        4,
        false,
        0..1,
    );
    let orig = &jobs[0].1;

    let cases = [
        (0usize, "かなalpha 日本 beta"),
        (2, "alかなpha 日本 beta"),
        (6, "alpha かな日本 beta"),
        (7, "alpha 日かな本 beta"),
        (13, "alpha 日本 betaかな"),
    ];
    for (col, expected_text) in cases {
        let spliced =
            splice_preedit_into_layout_job(orig, col, "かな", &font_id, palette.editor_text);
        assert_eq!(spliced.text, expected_text);
        let mut cursor = 0usize;
        let mut saw_preedit = false;
        for sec in &spliced.sections {
            assert_eq!(sec.byte_range.start, cursor, "sections must be contiguous");
            assert!(sec.byte_range.end > sec.byte_range.start);
            assert!(spliced.text.is_char_boundary(sec.byte_range.start));
            assert!(spliced.text.is_char_boundary(sec.byte_range.end));
            if &spliced.text[sec.byte_range.clone()] == "かな" {
                saw_preedit = true;
                assert_eq!(sec.format.color, palette.editor_text);
            }
            cursor = sec.byte_range.end;
        }
        assert_eq!(cursor, spliced.text.len());
        assert!(saw_preedit);
    }

    // Verify prefix and shifted suffix keep their original colors and backgrounds.
    let mid = splice_preedit_into_layout_job(orig, 7, "かな", &font_id, palette.editor_text);
    let sec_colors: Vec<(&str, Color32, Color32)> = mid
        .sections
        .iter()
        .map(|s| (&mid.text[s.byte_range.clone()], s.format.color, s.format.background))
        .collect();
    assert_eq!(
        sec_colors,
        vec![
            ("alpha ", Color32::RED, Color32::TRANSPARENT),
            ("日", Color32::GREEN, Color32::YELLOW),
            ("かな", palette.editor_text, Color32::TRANSPARENT),
            ("本", Color32::GREEN, Color32::YELLOW),
            (" beta", Color32::BLUE, Color32::YELLOW),
        ]
    );

    // Splicing into an empty line produces a single valid preedit section with single-row layout.
    let empty_job = egui::text::LayoutJob::default();
    let spliced_empty =
        splice_preedit_into_layout_job(&empty_job, 0, "にほん", &font_id, palette.editor_text);
    assert_eq!(spliced_empty.text, "にほん");
    assert!(!spliced_empty.break_on_newline);
    assert_eq!(spliced_empty.sections.len(), 1);
    assert_eq!(spliced_empty.sections[0].byte_range, 0.."にほん".len());

    // Rendering preedit over a wrapped tabbed line with whitespace and both selection directions
    // succeeds cleanly and keeps IMEOutput anchored to the preedit span.
    let ctx = egui::Context::default();
    let mappings = CompiledFiletypeMappings::default();
    let mut pane = EditorPane::new("wrap_ime".into(), None, None, false, &mappings, ThemeId::Dark);
    pane.set_buffer(
        TextBuffer::from_str_content("\talpha beta gamma delta\n"),
        None,
        &mappings,
    );
    let wrap_opts = EditorViewOptions {
        wrap_lines: true,
        wrap_width: 12,
        tab_width: 4,
        show_whitespace: true,
        ..EditorViewOptions::default()
    };
    let run_wrap = |pane: &mut EditorPane, events: Vec<Event>, request_focus: bool| {
        ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(400.0, 200.0))),
                events,
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let _ = pane.show(
                        ui,
                        Id::new("wrap_ime_pane"),
                        &font_id,
                        0,
                        wrap_opts,
                        &palette,
                        ui.available_rect_before_wrap(),
                        request_focus,
                        true,
                        EditorContextMenuState::default(),
                        |_| RowDecoration::default(),
                    );
                });
            },
        )
        .platform_output
        .ime
    };
    let _ = run_wrap(&mut pane, vec![], true);
    let _ = run_wrap(&mut pane, vec![], false);
    // Selection with cursor == sel_start (right-to-left) and cursor == sel_end (left-to-right).
    for (anchor, cursor) in [
        (Pos { line: 0, col: 10 }, Pos { line: 0, col: 3 }),
        (Pos { line: 0, col: 1 }, Pos { line: 0, col: 5 }),
    ] {
        pane.anchor = Some(anchor);
        pane.cursor = cursor;
        let ime = run_wrap(
            &mut pane,
            vec![Event::Ime(egui::ImeEvent::Preedit("日本語".into()))],
            false,
        )
        .expect("wrapped tabbed pane with selection must emit IMEOutput during preedit");
        assert_eq!(ime.rect, ime.cursor_rect);
        assert!(ime.rect.width() > 10.0);
    }
}

#[test]
fn wrapped_windowed_layout_matches_full_line_layout_with_and_without_whitespace() {
    let palette = Palette::for_theme(ThemeId::Dark);
    let font_id = FontId::monospace(13.0);
    let line = "alpha beta 日本語テスト gamma delta 中文测试 epsilon zeta 한국어 eta theta iota\n";
    let buf = TextBuffer::from_str_content(line);
    let raw = buf.line_text(0);
    // Spans intentionally cross the visible segment window (2..5 at wrap_width=12, chars 24..60).
    let syntax_spans = vec![(0..5, Color32::RED), (20..36, Color32::GREEN), (52..65, Color32::BLUE)];
    let inline_spans = vec![(17..32, Color32::YELLOW), (44..62, Color32::LIGHT_BLUE)];
    let search_span = Some(28..40);

    for show_ws in [false, true] {
        let (fast_jobs, fast_tab_map, fast_vis_len) = build_line_layout_jobs_for_row(
            &buf,
            0,
            &syntax_spans,
            &inline_spans,
            search_span.as_ref(),
            &font_id,
            &palette,
            Some(12),
            4,
            show_ws,
            None,
            None,
            2..5,
        );
        let (full_jobs, _, full_vis_len) = build_line_layout_jobs(
            &raw,
            &syntax_spans,
            &inline_spans,
            search_span.as_ref(),
            &font_id,
            &palette,
            Some(12),
            4,
            show_ws,
            2..5,
        );
        assert!(fast_tab_map.is_none());
        assert_eq!(fast_vis_len, full_vis_len);
        assert_eq!(fast_jobs.len(), full_jobs.len());
        for ((fi, fj), (gi, gj)) in fast_jobs.iter().zip(full_jobs.iter()) {
            assert_eq!(fi, gi);
            assert_eq!(fj.text, gj.text);
            assert_eq!(fj.sections.len(), gj.sections.len());
            for (fs, gs) in fj.sections.iter().zip(gj.sections.iter()) {
                assert_eq!(fs.byte_range, gs.byte_range);
                assert_eq!(fs.format.color, gs.format.color);
                assert_eq!(fs.format.background, gs.format.background);
            }
        }
    }
}

#[test]
fn wrap_layout_caches_visual_lengths_across_width_changes_and_edits() {
    let mut initial = String::new();
    for i in 0..150 {
        if i % 11 == 0 {
            initial.push('\n');
            continue;
        }
        if i % 3 == 0 {
            initial.push('\t');
        }
        initial.push_str(&"ab".repeat(i % 9 + 1));
        if i % 5 == 0 {
            initial.push_str("\t日本語");
        }
        initial.push('\n');
    }
    let mut buf = TextBuffer::from_str_content(&initial);
    let mut layout = WrapLayout::default();

    let verify_sweep = |buf: &TextBuffer, layout: &mut WrapLayout| {
        let lc = buf.editor_line_count();
        for tab_w in [4usize, 8, 2] {
            for wrap_w in [Some(1), Some(4), Some(7), Some(13), Some(40), Some(200), None, Some(10)]
            {
                layout.sync(buf, wrap_w, tab_w);
                let mut reference = WrapLayout::default();
                reference.sync(buf, wrap_w, tab_w);
                assert_eq!(
                    layout.total_visual_rows(lc),
                    reference.total_visual_rows(lc),
                    "total mismatch for wrap_w={wrap_w:?}, tab_w={tab_w}"
                );
                for line in 0..=lc {
                    assert_eq!(
                        layout.line_to_visual_start(line, lc),
                        reference.line_to_visual_start(line, lc),
                        "line_to_visual_start mismatch at line {line} wrap_w={wrap_w:?} tab_w={tab_w}"
                    );
                }
                if wrap_w.is_some() {
                    for line in 0..lc {
                        assert_eq!(
                            layout.line_has_tab(line, buf.revision()),
                            reference.line_has_tab(line, buf.revision()),
                            "line_has_tab mismatch at line {line}"
                        );
                    }
                }
            }
        }
    };

    verify_sweep(&buf, &mut layout);

    // Line 1 is initially tab-free ("abab"); inserting and removing a tab updates `line_has_tab`.
    layout.sync(&buf, Some(10), 4);
    assert_eq!(layout.line_has_tab(1, buf.revision()), Some(false));
    let p1 = buf.pos_to_char(Pos { line: 1, col: 2 });
    buf.replace_chars(p1..p1, "\t", Pos::default(), None, EditGroup::Discrete);
    layout.sync(&buf, Some(10), 4);
    assert_eq!(layout.line_has_tab(1, buf.revision()), Some(true));
    verify_sweep(&buf, &mut layout);

    layout.sync(&buf, Some(10), 4);
    buf.replace_chars(p1..p1 + 1, "", Pos::default(), None, EditGroup::Discrete);
    layout.sync(&buf, Some(10), 4);
    assert_eq!(layout.line_has_tab(1, buf.revision()), Some(false));

    // Multi-line insert and delete keep cached lengths consistent across subsequent width changes.
    let p64 = buf.pos_to_char(Pos { line: 64, col: 0 });
    buf.replace_chars(p64..p64, "\tadded\nplain\n\t\twide\n", Pos::default(), None, EditGroup::Discrete);
    layout.sync(&buf, Some(10), 4);
    verify_sweep(&buf, &mut layout);

    let d0 = buf.pos_to_char(Pos { line: 63, col: 0 });
    let d1 = buf.pos_to_char(Pos { line: 68, col: 0 });
    layout.sync(&buf, Some(10), 4);
    buf.replace_chars(d0..d1, "", Pos::default(), None, EditGroup::Discrete);
    layout.sync(&buf, Some(10), 4);
    verify_sweep(&buf, &mut layout);
}

#[test]
fn layout_jobs_skip_space_tab_map_reuse_tab_map_truncate_unwrapped_and_search_span() {
    let palette = Palette::for_theme(ThemeId::Dark);
    let font_id = FontId::monospace(13.0);

    // Tab-free lines with whitespace visible avoid allocating a 1:1 TabMap.
    let (ws_jobs, ws_tab_map, ws_vis_len) =
        build_line_layout_jobs("a b c", &[], &[], None, &font_id, &palette, None, 4, true, 0..1);
    assert!(ws_tab_map.is_none());
    assert_eq!(ws_vis_len, 5);
    assert_eq!(ws_jobs[0].1.text, "a·b·c");

    // Reusing a cached TabMap on wrapped tabbed lines matches full expansion across straddling tabs.
    for (line, wrap_w, tab_w) in [
        ("12345678\txy\t日本語 alpha\tbeta\n", 10usize, 4usize),
        ("\t\ta\tb\n", 4, 6),
        ("\ta\n", 8, 16),
    ] {
        let buf = TextBuffer::from_str_content(line);
        let raw = buf.line_text(0);
        let syntax_spans = vec![(0..raw.len().min(9), Color32::RED)];
        let inline_spans = vec![(raw.len().min(4)..raw.len().min(14), Color32::YELLOW)];
        let search_span = Some(raw.len().min(6)..raw.len().min(12));
        for show_ws in [false, true] {
            let (_, cached_map, full_vis_len) = build_line_layout_jobs(
                &raw,
                &syntax_spans,
                &inline_spans,
                search_span.as_ref(),
                &font_id,
                &palette,
                Some(wrap_w),
                tab_w,
                show_ws,
                0..1,
            );
            let cached_map = cached_map.expect("tabbed line should produce a TabMap");
            for seg_range in [0..1, 1..2, 2..3, 0..2, 1..4] {
                let (reused_jobs, returned_map, reused_vis_len) = build_line_layout_jobs_for_row(
                    &buf,
                    0,
                    &syntax_spans,
                    &inline_spans,
                    search_span.as_ref(),
                    &font_id,
                    &palette,
                    Some(wrap_w),
                    tab_w,
                    show_ws,
                    Some(true),
                    Some(&cached_map),
                    seg_range.clone(),
                );
                let (ref_jobs, _, _) = build_line_layout_jobs(
                    &raw,
                    &syntax_spans,
                    &inline_spans,
                    search_span.as_ref(),
                    &font_id,
                    &palette,
                    Some(wrap_w),
                    tab_w,
                    show_ws,
                    seg_range,
                );
                assert!(returned_map.is_none());
                assert_eq!(reused_vis_len, full_vis_len);
                assert_eq!(reused_jobs.len(), ref_jobs.len());
                for ((ri, rj), (fi, fj)) in reused_jobs.iter().zip(ref_jobs.iter()) {
                    assert_eq!(ri, fi);
                    assert_eq!(rj.text, fj.text);
                    assert_eq!(rj.sections.len(), fj.sections.len());
                    for (rs, fs) in rj.sections.iter().zip(fj.sections.iter()) {
                        assert_eq!(rs.byte_range, fs.byte_range);
                        assert_eq!(rs.format.color, fs.format.color);
                        assert_eq!(rs.format.background, fs.format.background);
                    }
                }
            }
        }
    }

    // Oversized unwrapped lines truncate at a UTF-8 boundary and append a muted suffix verbatim.
    let mut long = "a".repeat(MAX_UNWRAPPED_LAYOUT_BYTES - 1);
    long.push_str("étail\n");
    let long_buf = TextBuffer::from_str_content(&long);
    let past_cap_span = [(0..MAX_UNWRAPPED_LAYOUT_BYTES + 10, Color32::GREEN)];
    let (trunc_jobs, _, _) = build_line_layout_jobs_for_row(
        &long_buf,
        0,
        &past_cap_span,
        &[],
        None,
        &font_id,
        &palette,
        None,
        4,
        true,
        Some(false),
        None,
        0..1,
    );
    assert_eq!(trunc_jobs.len(), 1);
    let job = &trunc_jobs[0].1;
    assert_eq!(
        job.text.len(),
        (MAX_UNWRAPPED_LAYOUT_BYTES - 1) + TRUNCATED_LINE_SUFFIX.len()
    );
    assert!(job.text.ends_with(TRUNCATED_LINE_SUFFIX));
    let last_sec = job.sections.last().expect("suffix section expected");
    assert_eq!(&job.text[last_sec.byte_range.clone()], TRUNCATED_LINE_SUFFIX);
    assert_eq!(last_sec.format.color, palette.muted);

    // `search_span_for_row` computes clamped UTF-8 byte offsets without allocating the line.
    let mappings = CompiledFiletypeMappings::default();
    let mut pane = EditorPane::new("s".into(), None, None, false, &mappings, ThemeId::Dark);
    pane.set_buffer(TextBuffer::from_str_content("aé🦀z\nnext\n"), None, &mappings);
    pane.search_match = Some((Pos { line: 0, col: 1 }, Pos { line: 0, col: 3 }));
    assert_eq!(pane.search_span_for_row(0), Some(1..7));
    pane.search_match = Some((Pos { line: 0, col: 2 }, Pos { line: 0, col: 99 }));
    assert_eq!(pane.search_span_for_row(0), Some(3..8));
    pane.search_match = Some((Pos { line: 0, col: 0 }, Pos { line: 1, col: 1 }));
    assert_eq!(pane.search_span_for_row(0), None);
    assert_eq!(pane.search_span_for_row(50), None);
}

#[test]
fn save_and_save_as_clear_notice_only_for_matching_writable_targets() {
    let dir = tempfile::tempdir().unwrap();
    let mappings = CompiledFiletypeMappings::default();
    let path_a = dir.path().join("a.txt");
    let path_b = dir.path().join("b.txt");
    let path_c = dir.path().join("c.txt");

    // Saving when `path == save_path` clears the notice.
    let mut pane = EditorPane::new(
        "a.txt".into(),
        Some(path_a.clone()),
        Some(path_a.clone()),
        false,
        &mappings,
        ThemeId::Dark,
    );
    pane.notice = Some("missing".into());
    pane.save().unwrap();
    assert_eq!(pane.notice, None);

    // Saving to a distinct `save_path` (`--output`) preserves the notice.
    pane.save_path = Some(path_b.clone());
    pane.notice = Some("input missing".into());
    pane.save().unwrap();
    assert_eq!(pane.notice.as_deref(), Some("input missing"));

    // Saving when `path` is `None` clears the notice.
    pane.path = None;
    pane.save().unwrap();
    assert_eq!(pane.notice, None);

    // Writable `save_as` clears the notice; read-only `save_as` preserves it.
    let registry = crate::shared_buf::BufferRegistry::new();
    pane.notice = Some("stale".into());
    assert!(pane.save_as(path_c, &mappings, &registry).unwrap());
    assert_eq!(pane.notice, None);

    pane.read_only = true;
    pane.notice = Some("keep ro notice".into());
    assert!(!pane.save_as(path_b, &mappings, &registry).unwrap());
    assert_eq!(pane.notice.as_deref(), Some("keep ro notice"));
}

#[test]
fn vertical_nav_escapes_wide_wrapped_tab_and_tracks_visual_col_unwrapped() {
    let ctx = egui::Context::default();
    let mappings = CompiledFiletypeMappings::default();

    // Wrapped tab wider than wrap_width: ArrowUp from 'a' on seg 2 escapes to raw col 0.
    let id_wrap = Id::new("test_wide_tab_wrap");
    let mut wrap_pane = EditorPane::new("w".into(), None, None, false, &mappings, ThemeId::Dark);
    wrap_pane.set_buffer(TextBuffer::from_str_content("\ta"), None, &mappings);
    let wrap_opts = EditorViewOptions {
        wrap_lines: true,
        wrap_width: 8,
        tab_width: 16,
        ..EditorViewOptions::default()
    };
    run_pane_frame_with_opts(&ctx, &mut wrap_pane, id_wrap, RawInput::default(), true, wrap_opts);
    run_pane_frame_with_opts(&ctx, &mut wrap_pane, id_wrap, RawInput::default(), false, wrap_opts);
    wrap_pane.cursor = Pos { line: 0, col: 1 };
    let up = RawInput {
        events: vec![key_event(Key::ArrowUp)],
        ..Default::default()
    };
    run_pane_frame_with_opts(&ctx, &mut wrap_pane, id_wrap, up, false, wrap_opts);
    assert_eq!(wrap_pane.cursor, Pos { line: 0, col: 0 });
    let down = RawInput {
        events: vec![key_event(Key::ArrowDown)],
        ..Default::default()
    };
    run_pane_frame_with_opts(&ctx, &mut wrap_pane, id_wrap, down, false, wrap_opts);
    assert_eq!(wrap_pane.cursor, Pos { line: 0, col: 1 });

    // Unwrapped vertical navigation tracks visual columns across tabs.
    let ctx2 = egui::Context::default();
    let id_unwrap = Id::new("test_unwrapped_tab_nav");
    let mut pane = EditorPane::new("u".into(), None, None, false, &mappings, ThemeId::Dark);
    pane.set_buffer(TextBuffer::from_str_content("\tx\n012345\n"), None, &mappings);
    let opts = EditorViewOptions {
        wrap_lines: false,
        tab_width: 4,
        ..EditorViewOptions::default()
    };
    run_pane_frame_with_opts(&ctx2, &mut pane, id_unwrap, RawInput::default(), true, opts);
    run_pane_frame_with_opts(&ctx2, &mut pane, id_unwrap, RawInput::default(), false, opts);
    pane.cursor = Pos { line: 0, col: 1 };
    run_pane_frame_with_opts(
        &ctx2,
        &mut pane,
        id_unwrap,
        RawInput {
            events: vec![key_event(Key::ArrowDown)],
            ..Default::default()
        },
        false,
        opts,
    );
    assert_eq!(pane.cursor, Pos { line: 1, col: 4 });
    run_pane_frame_with_opts(
        &ctx2,
        &mut pane,
        id_unwrap,
        RawInput {
            events: vec![key_event(Key::ArrowUp)],
            ..Default::default()
        },
        false,
        opts,
    );
    assert_eq!(pane.cursor, Pos { line: 0, col: 1 });
}

#[test]
fn noop_paste_text_and_ime_commit_do_not_mark_edited() {
    let ctx = egui::Context::default();
    let id = Id::new("test_noop_edits");
    let mappings = CompiledFiletypeMappings::default();
    let mut pane = EditorPane::new("n".into(), None, None, false, &mappings, ThemeId::Dark);
    pane.set_buffer(TextBuffer::from_str_content("ab"), None, &mappings);
    run_pane_frame(&ctx, &mut pane, id, RawInput::default(), true);
    run_pane_frame(&ctx, &mut pane, id, RawInput::default(), false);

    let out_paste = run_pane_frame(
        &ctx,
        &mut pane,
        id,
        RawInput {
            events: vec![Event::Paste(String::new())],
            ..Default::default()
        },
        false,
    );
    assert!(!out_paste.edited);
    assert!(!pane.buf.is_dirty());

    pane.anchor = Some(Pos { line: 0, col: 0 });
    pane.cursor = Pos { line: 0, col: 2 };
    let out_text = run_pane_frame(
        &ctx,
        &mut pane,
        id,
        RawInput {
            events: vec![Event::Text("ab".into())],
            ..Default::default()
        },
        false,
    );
    assert!(!out_text.edited);
    assert!(!pane.buf.is_dirty());

    pane.anchor = Some(Pos { line: 0, col: 0 });
    pane.cursor = Pos { line: 0, col: 2 };
    let out_ime = run_pane_frame(
        &ctx,
        &mut pane,
        id,
        RawInput {
            events: vec![Event::Ime(egui::ImeEvent::Commit("ab".into()))],
            ..Default::default()
        },
        false,
    );
    assert!(!out_ime.edited);
    assert!(!pane.buf.is_dirty());
}

#[test]
fn unwrapped_tab_line_caps_expanded_columns_and_clamps_cursor_scroll() {
    use super::line_layout::{
        build_line_layout_jobs_for_row, MAX_UNWRAPPED_LAYOUT_COLS, TRUNCATED_LINE_SUFFIX,
    };

    let tabs = "\t".repeat(16_384);
    let buf = TextBuffer::from_str_content(&tabs);
    let palette = Palette::for_theme(ThemeId::Dark);
    let font_id = FontId::monospace(13.0);
    let (jobs, _, vis_len) = build_line_layout_jobs_for_row(
        &buf,
        0,
        &[],
        &[],
        None,
        &font_id,
        &palette,
        None,
        32,
        false,
        None,
        None,
        0..1,
    );
    assert!(vis_len <= MAX_UNWRAPPED_LAYOUT_COLS, "vis_len={vis_len}");
    assert!(jobs[0].1.text.ends_with(TRUNCATED_LINE_SUFFIX));

    let huge = "a".repeat(MAX_UNWRAPPED_LAYOUT_COLS * 4);
    let mappings = CompiledFiletypeMappings::default();
    let mut pane = EditorPane::new("test".into(), None, None, false, &mappings, ThemeId::Dark);
    pane.set_buffer(TextBuffer::from_str_content(&huge), None, &mappings);
    pane.cursor = Pos {
        line: 0,
        col: MAX_UNWRAPPED_LAYOUT_COLS * 4,
    };
    pane.ensure_cursor_visible(16.0, 200.0, 400.0, 8.0, None);
    let max_expected_x = MAX_UNWRAPPED_LAYOUT_COLS as f32 * 8.0;
    assert!(pane.scroll_x <= max_expected_x, "scroll_x={}", pane.scroll_x);

    // Multi-byte UTF-8 lines truncate by byte cap (`128 KiB / 3 = 43_690` chars),
    // so both `estimated_max_cols` and uncached cursor scrolling stay bounded there.
    let multibyte = "─".repeat(MAX_UNWRAPPED_LAYOUT_COLS);
    let expected_chars = super::line_layout::MAX_UNWRAPPED_LAYOUT_BYTES / 3;
    pane.set_buffer(TextBuffer::from_str_content(&multibyte), None, &mappings);
    pane.ensure_estimated_max_cols(8);
    assert!(
        pane.estimated_max_cols <= expected_chars + TRUNCATED_LINE_SUFFIX.chars().count(),
        "estimated_max_cols={}",
        pane.estimated_max_cols
    );
    assert!(pane.estimated_max_cols >= expected_chars);

    // Shrinking `tab_width` recomputes `estimated_max_cols` instead of pinning the
    // wider estimate from the earlier tab width.
    pane.set_buffer(TextBuffer::from_str_content(&tabs), None, &mappings);
    pane.ensure_estimated_max_cols(32);
    let wide_est = pane.estimated_max_cols;
    pane.ensure_estimated_max_cols(2);
    assert!(
        pane.estimated_max_cols < wide_est / 2,
        "expected estimate to shrink from {wide_est}, got {}",
        pane.estimated_max_cols
    );

    pane.set_buffer(TextBuffer::from_str_content(&multibyte), None, &mappings);
    pane.cursor = Pos {
        line: 0,
        col: MAX_UNWRAPPED_LAYOUT_COLS,
    };
    pane.scroll_x = 0.0;
    pane.ensure_cursor_visible(16.0, 200.0, 400.0, 8.0, None);
    assert!(
        pane.scroll_x <= expected_chars as f32 * 8.0,
        "multibyte scroll_x={} exceeded byte-truncated width",
        pane.scroll_x
    );
}

#[test]
fn sync_from_shared_clamps_cursor_selection_and_updates_wrap_layout() {
    let mappings = CompiledFiletypeMappings::default();
    let shared = crate::shared_buf::SharedBuffer::new_standalone(TextBuffer::from_str_content(
        "long line zero that wraps\nsecond line\nthird line\n",
    ));
    let mut pane_a = EditorPane::new("A".into(), None, None, false, &mappings, ThemeId::Dark);
    let mut pane_b = EditorPane::new("B".into(), None, None, false, &mappings, ThemeId::Dark);
    pane_a.attach_shared(shared.clone(), None, &mappings);
    pane_b.attach_shared(shared, None, &mappings);

    let wrap_opts = EditorViewOptions {
        wrap_lines: true,
        wrap_width: 10,
        ..EditorViewOptions::default()
    };
    pane_b.sync_wrap_layout(wrap_opts);
    let before_rows = pane_b.total_visual_rows();
    assert!(before_rows > 3);

    // Place pane B's cursor and anchor on line 2 (which will be removed by pane A).
    pane_b.anchor = Some(Pos { line: 1, col: 4 });
    pane_b.cursor = Pos { line: 2, col: 9 };

    assert!(pane_a.replace_content("short\n"));
    let sync = pane_b.sync_from_shared(Some(&mappings));
    assert!(sync.content_changed);
    assert!(!sync.doc_replaced);
    assert_eq!(pane_b.cursor, Pos { line: 1, col: 0 });
    assert_eq!(pane_b.anchor, Some(Pos { line: 1, col: 0 }));
    assert_eq!(pane_b.total_visual_rows(), 2);
}
