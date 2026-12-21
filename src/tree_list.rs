use std::path::{Path, PathBuf};

use eframe::egui::{self, Ui};

/// Joins `root` and `rel_path` and lexically normalizes the result against the
/// current working directory when relative, producing a clean full path string
/// for clipboard copy actions even when the entry does not exist on disk.
pub fn full_path_for_copy(root: &Path, rel_path: &Path) -> String {
    let joined = root.join(rel_path);
    let owned_cwd = joined
        .is_relative()
        .then(|| std::env::current_dir().ok())
        .flatten();
    crate::normalize_path(&joined, owned_cwd.as_deref())
        .display()
        .to_string()
}

/// Allocates a row rectangle of `size` and interacts with it under a stable
/// semantic `id`, keeping virtualized `ScrollArea::show_rows` interactions and
/// open context menus bound to row identity across scrolling and list updates.
pub fn allocate_row_with_id(
    ui: &mut Ui,
    size: egui::Vec2,
    id: egui::Id,
) -> (egui::Rect, egui::Response) {
    let (_, rect) = ui.allocate_space(size);
    let resp = ui.interact(rect, id, egui::Sense::click());
    (rect, resp)
}

/// Per-row outcome returned by [`show_row_context_menu`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowMenuStatus {
    Closed,
    JustClosed(egui::Id),
    Open(egui::Id),
}

/// Aggregates [`RowMenuStatus`] across rendered rows in a frame so stale open
/// context menus are closed when their owning row is no longer rendered, without
/// issuing synthetic `ui.interact` calls against rows that were rendered normally.
#[derive(Default)]
pub struct RowMenuFrameTracker {
    status: Option<RowMenuStatus>,
}

impl RowMenuFrameTracker {
    pub fn record(&mut self, status: RowMenuStatus) {
        match status {
            RowMenuStatus::Closed => {}
            RowMenuStatus::JustClosed(id) => {
                if !matches!(self.status, Some(RowMenuStatus::Open(_))) {
                    self.status = Some(RowMenuStatus::JustClosed(id));
                }
            }
            RowMenuStatus::Open(id) => {
                self.status = Some(RowMenuStatus::Open(id));
            }
        }
    }

    pub fn finish(self, ui: &Ui, tracked_id: &mut Option<egui::Id>) {
        match self.status {
            Some(RowMenuStatus::Open(id)) => {
                *tracked_id = Some(id);
            }
            Some(RowMenuStatus::JustClosed(_)) => {
                *tracked_id = None;
            }
            Some(RowMenuStatus::Closed) | None => {
                if let Some(stale_id) = tracked_id.take() {
                    let dummy = ui.interact(egui::Rect::NOTHING, stale_id, egui::Sense::empty());
                    if dummy.context_menu_opened() {
                        dummy.context_menu(|ui| ui.close_menu());
                        ui.ctx().request_repaint();
                    }
                }
            }
        }
    }
}

/// Shows a row context menu while `ui` is enabled, closes any open menu when `ui`
/// becomes disabled (for example while a modal overlays the view), consumes `Escape`
/// when it dismisses the menu, and reports whether the menu is open or just closed.
pub fn show_row_context_menu(
    ui: &Ui,
    resp: &egui::Response,
    add_contents: impl FnOnce(&mut Ui),
) -> RowMenuStatus {
    let menu_was_open = resp.context_menu_opened();
    if ui.is_enabled() {
        resp.context_menu(add_contents);
    } else if menu_was_open {
        resp.context_menu(|ui| ui.close_menu());
        ui.ctx().request_repaint();
    }
    let menu_is_open = resp.context_menu_opened();
    if menu_was_open && !menu_is_open && ui.is_enabled() {
        let _ = ui.input_mut(crate::escape_shortcut_pressed);
    }
    if menu_is_open {
        RowMenuStatus::Open(resp.id)
    } else if menu_was_open {
        RowMenuStatus::JustClosed(resp.id)
    } else {
        RowMenuStatus::Closed
    }
}

/// Closes any tracked context menu when row rendering is skipped (e.g. error or empty view).
pub fn clear_open_context_menu(ui: &Ui, tracked_id: &mut Option<egui::Id>) {
    RowMenuFrameTracker::default().finish(ui, tracked_id);
}

/// Result of rendering a tree view's toolbar filter text box.
pub struct FilterInputOutcome {
    pub changed: bool,
    pub focused: bool,
}

/// Renders the toolbar filter text input for a tree view, focusing and selecting
/// its contents when `focus_requested` is true (e.g. via `Ctrl+F`).
pub fn show_filter_text_edit(
    ui: &mut Ui,
    id: egui::Id,
    query: &mut String,
    hint: &str,
    hover: &str,
    focus_requested: bool,
) -> FilterInputOutcome {
    let mut output = egui::TextEdit::singleline(query)
        .id(id)
        .desired_width(160.0)
        .hint_text(hint)
        .show(ui);
    let resp = output.response.on_hover_text(hover);
    if focus_requested {
        resp.request_focus();
        if !query.is_empty() {
            let len = query.chars().count();
            output
                .state
                .cursor
                .set_char_range(Some(egui::text::CCursorRange::two(
                    egui::text::CCursor::new(0),
                    egui::text::CCursor::new(len),
                )));
            output.state.store(ui.ctx(), resp.id);
        }
    }
    FilterInputOutcome {
        changed: resp.changed(),
        // Treat the frame that blurs the input (e.g. Escape/Enter) as still
        // filter-owned so the same keypress does not also trigger tree actions.
        focused: resp.has_focus() || resp.lost_focus() || focus_requested,
    }
}

/// Stable selection key distinguishing files from directories that share the same
/// tree-relative path (e.g. a symlink or type-changed entry in a Git diff).
pub type TreeRowKey = (PathBuf, bool);

/// Shared selection, scroll, and keyboard-navigation state for virtualized tree
/// views (`DirDiffTab` and `GitVcsTab`).
pub struct TreeListState {
    pub selected_row: Option<usize>,
    pub selected_key: Option<TreeRowKey>,
    pub scroll_y: f32,
    pub viewport_h: f32,
    pub last_row_stride: Option<f32>,
    pub open_context_menu_id: Option<egui::Id>,
}

impl Default for TreeListState {
    fn default() -> Self {
        Self::new()
    }
}

impl TreeListState {
    pub fn new() -> Self {
        Self {
            selected_row: None,
            selected_key: None,
            scroll_y: 0.0,
            viewport_h: 400.0,
            last_row_stride: None,
            open_context_menu_id: None,
        }
    }

    pub fn is_context_menu_open(&self) -> bool {
        self.open_context_menu_id.is_some()
    }

    pub fn clear_selection(&mut self) {
        self.selected_row = None;
        self.selected_key = None;
    }

    pub fn set_selected_row(
        &mut self,
        row: Option<usize>,
        len: usize,
        key_of: impl FnOnce(usize) -> TreeRowKey,
    ) {
        self.selected_row = row.filter(|&i| i < len);
        self.selected_key = self.selected_row.map(key_of);
    }

    /// Re-resolves `selected_row` from `selected_key` after the flat row list is rebuilt.
    pub fn restore_selection(&mut self, len: usize, key_matches: impl Fn(usize, &TreeRowKey) -> bool) {
        self.selected_row = self
            .selected_key
            .as_ref()
            .and_then(|target| (0..len).find(|&idx| key_matches(idx, target)));
    }

    /// Steps selection forward (`delta >= 0`) or backward (`delta < 0`) across rows
    /// matching `is_match`, wrapping at list boundaries, and returns any needed scroll offset.
    pub fn step_matching(
        &mut self,
        delta: i32,
        len: usize,
        row_stride: f32,
        is_match: impl Fn(usize) -> bool,
        key_of: impl FnOnce(usize) -> TreeRowKey,
    ) -> Option<f32> {
        let matching: Vec<usize> = (0..len).filter(|&i| is_match(i)).collect();
        if matching.is_empty() {
            return None;
        }
        let target = match (self.selected_row, delta >= 0) {
            (Some(cur), true) => *matching.iter().find(|&&i| i > cur).unwrap_or(&matching[0]),
            (Some(cur), false) => *matching
                .iter()
                .rev()
                .find(|&&i| i < cur)
                .unwrap_or(matching.last().unwrap()),
            (None, true) => matching[0],
            (None, false) => *matching.last().unwrap(),
        };
        self.set_selected_row(Some(target), len, key_of);
        crate::scroll_row_into_view(target, self.scroll_y, self.viewport_h, row_stride)
    }

    pub fn rescale_scroll(&mut self, row_stride: f32, spacing_y: f32, len: usize) -> Option<f32> {
        crate::rescale_list_scroll(
            &mut self.scroll_y,
            &mut self.last_row_stride,
            row_stride,
            spacing_y,
            len,
            self.viewport_h,
        )
    }

    pub fn handle_keyboard_nav(
        &mut self,
        ui: &Ui,
        filter_focused: bool,
        len: usize,
        row_stride: f32,
        key_of: impl FnOnce(usize) -> TreeRowKey,
    ) -> Option<f32> {
        let prev_selected = self.selected_row;
        let scroll_to = crate::handle_list_keyboard_nav(
            ui,
            filter_focused,
            &mut self.selected_row,
            len,
            self.scroll_y,
            self.viewport_h,
            row_stride,
        );
        if self.selected_row != prev_selected {
            self.selected_key = self.selected_row.map(key_of);
        }
        scroll_to
    }

    pub fn sync_viewport(&mut self, offset_y: f32, inner_height: f32, min_viewport_h: f32) {
        self.scroll_y = offset_y.max(0.0);
        self.viewport_h = inner_height.max(min_viewport_h);
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use eframe::egui::{self, Modifiers, PointerButton, Pos2, RawInput};

    pub(crate) fn find_text_rect(
        shapes: &[egui::epaint::ClippedShape],
        predicate: &dyn Fn(&str) -> bool,
    ) -> Option<egui::Rect> {
        fn visit(
            shape: &egui::epaint::Shape,
            predicate: &dyn Fn(&str) -> bool,
        ) -> Option<egui::Rect> {
            match shape {
                egui::epaint::Shape::Text(t) if predicate(t.galley.text()) => {
                    Some(t.galley.rect.translate(t.pos.to_vec2()))
                }
                egui::epaint::Shape::Vec(v) => v.iter().find_map(|s| visit(s, predicate)),
                _ => None,
            }
        }
        shapes.iter().find_map(|c| visit(&c.shape, predicate))
    }

    pub(crate) fn find_text_center(
        shapes: &[egui::epaint::ClippedShape],
        predicate: &dyn Fn(&str) -> bool,
    ) -> Option<Pos2> {
        find_text_rect(shapes, predicate).map(|r| r.center())
    }

    pub(crate) fn copied_texts(out: &egui::FullOutput) -> Vec<String> {
        out.platform_output
            .commands
            .iter()
            .filter_map(|cmd| match cmd {
                egui::OutputCommand::CopyText(s) => Some(s.clone()),
                _ => None,
            })
            .collect()
    }

    pub(crate) fn pointer_button_input(
        pos: Pos2,
        button: PointerButton,
        pressed: bool,
    ) -> RawInput {
        RawInput {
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
        }
    }

    pub(crate) fn key_input(key: egui::Key, modifiers: Modifiers) -> RawInput {
        RawInput {
            events: vec![egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers,
            }],
            ..Default::default()
        }
    }

    /// Simulates a primary-button drag across `rect` followed by `Event::Copy` and
    /// returns any `OutputCommand::CopyText` payloads emitted by egui.
    pub(crate) fn drag_across_rect_and_copy(
        rect: egui::Rect,
        mut pump: impl FnMut(RawInput) -> egui::FullOutput,
    ) -> Vec<String> {
        let start = egui::pos2(rect.left() + 2.0, rect.center().y);
        let end = egui::pos2(rect.right() - 2.0, rect.center().y);
        let _ = pump(pointer_button_input(start, PointerButton::Primary, true));
        let _ = pump(RawInput {
            events: vec![egui::Event::PointerMoved(end)],
            ..Default::default()
        });
        let _ = pump(pointer_button_input(end, PointerButton::Primary, false));
        let copy_out = pump(RawInput {
            events: vec![egui::Event::Copy],
            ..Default::default()
        });
        copied_texts(&copy_out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restore_selection_distinguishes_file_and_dir_with_same_path() {
        let rows = [
            (PathBuf::from("foo"), true),
            (PathBuf::from("foo"), false),
        ];
        let mut state = TreeListState::new();
        state.set_selected_row(Some(1), rows.len(), |i| rows[i].clone());
        assert_eq!(state.selected_row, Some(1));
        assert_eq!(state.selected_key, Some((PathBuf::from("foo"), false)));

        // Reversed order after rescan still restores the file row, not the directory row.
        let reversed = [
            (PathBuf::from("foo"), false),
            (PathBuf::from("foo"), true),
        ];
        state.restore_selection(reversed.len(), |i, target| reversed[i] == *target);
        assert_eq!(state.selected_row, Some(0));
    }

    #[test]
    fn step_matching_wraps_forward_and_backward() {
        let rows = [
            (PathBuf::from("dir"), true),
            (PathBuf::from("dir/a.rs"), false),
            (PathBuf::from("b.rs"), false),
        ];
        let mut state = TreeListState::new();
        state.step_matching(1, rows.len(), 20.0, |i| !rows[i].1, |i| rows[i].clone());
        assert_eq!(state.selected_row, Some(1));
        state.step_matching(1, rows.len(), 20.0, |i| !rows[i].1, |i| rows[i].clone());
        assert_eq!(state.selected_row, Some(2));
        state.step_matching(1, rows.len(), 20.0, |i| !rows[i].1, |i| rows[i].clone());
        assert_eq!(state.selected_row, Some(1));
        state.step_matching(-1, rows.len(), 20.0, |i| !rows[i].1, |i| rows[i].clone());
        assert_eq!(state.selected_row, Some(2));
    }

    #[test]
    fn idle_keyboard_nav_preserves_hidden_selected_key() {
        let ctx = eframe::egui::Context::default();
        let rows = [
            (PathBuf::from("a.rs"), false),
            (PathBuf::from("b.rs"), false),
        ];
        let mut state = TreeListState::new();
        state.set_selected_row(Some(1), rows.len(), |i| rows[i].clone());
        // Simulate hiding row 1 via a filter: selected_row becomes None while selected_key stays set.
        state.restore_selection(1, |i, target| rows[i] == *target);
        assert_eq!(state.selected_row, None);
        assert_eq!(state.selected_key, Some((PathBuf::from("b.rs"), false)));

        // An idle frame with no navigation keys must not wipe selected_key.
        let _ = ctx.run(eframe::egui::RawInput::default(), |ctx| {
            eframe::egui::CentralPanel::default().show(ctx, |ui| {
                let _ = state.handle_keyboard_nav(ui, false, 1, 20.0, |i| rows[i].clone());
            });
        });
        assert_eq!(state.selected_row, None);
        assert_eq!(state.selected_key, Some((PathBuf::from("b.rs"), false)));

        // Unfiltering restores selection to row 1.
        state.restore_selection(rows.len(), |i, target| rows[i] == *target);
        assert_eq!(state.selected_row, Some(1));
    }

    #[test]
    fn full_path_for_copy_normalizes_absolute_and_relative_roots() {
        let temp = tempfile::tempdir().unwrap();
        let abs_root = temp.path().join("sub").join("..");
        let abs_rel = Path::new("src").join("main.rs");
        let abs = full_path_for_copy(&abs_root, &abs_rel);
        let expected_abs = crate::normalize_path(&temp.path().join(&abs_rel), None)
            .display()
            .to_string();
        assert_eq!(abs, expected_abs);

        let rel_path = Path::new("dir").join("file.txt");
        let rel = full_path_for_copy(Path::new("."), &rel_path);
        let expected_rel = crate::normalize_path(&std::env::current_dir().unwrap().join(&rel_path), None)
            .display()
            .to_string();
        assert_eq!(rel, expected_rel);
    }
}
