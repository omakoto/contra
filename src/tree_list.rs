use std::path::PathBuf;

use eframe::egui::{self, Ui};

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
        }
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
}
