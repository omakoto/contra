//! Tab bar rendering for both orientations (horizontal strip along the top, or a
//! resizable vertical list on the left), including drag-and-drop reordering and
//! the per-tab context menu.

use std::sync::Arc;

use eframe::egui::{
    self, emath::GuiRounding as _, panel::PanelState, Align, Align2, Button, CursorIcon, Id,
    Layout, Pos2, Rangef, Rect, Response, RichText, ScrollArea, Sense, SidePanel, TextStyle,
    TextWrapMode, TopBottomPanel, Ui, Vec2, WidgetInfo, WidgetText, WidgetType,
};

use crate::context_menu::{
    is_open_for, lock_focus_if_open, row_menu_anchor, show_context_menu, RowMenuFrameTracker,
};
use crate::self_update::TabBarUpdateBadge;
use crate::settings::{TabBarPosition, MAX_VERTICAL_TAB_BAR_WIDTH, MIN_VERTICAL_TAB_BAR_WIDTH};
use crate::theme::Palette;

use super::{
    surrender_focus_and_popups, ContraApp, RESTORE_TAB_SHORTCUT_LABEL, SETTINGS_SHORTCUT_LABEL,
};

/// The panel ids must differ between orientations because egui remembers each
/// panel's size by id, and a full-width strip's size is meaningless for a sidebar.
const HORIZONTAL_PANEL_ID: &str = "tab_bar";
const VERTICAL_PANEL_ID: &str = "tab_bar_left";

/// Largest share of the window the vertical tab bar may cover, so a wide saved
/// width cannot starve the content area of a narrow window.
const MAX_VERTICAL_WINDOW_FRACTION: f32 = 0.4;

const CLOSE_BUTTON_SIZE: f32 = 16.0;
/// How far the pointer may stray sideways from the tab strip during a drag before
/// the drop target is dropped, which makes releasing there a no-op.
const DRAG_CROSS_AXIS_TOLERANCE: f32 = 48.0;
const AUTO_SCROLL_EDGE: f32 = 24.0;
const AUTO_SCROLL_MAX_SPEED: f32 = 700.0;

/// An in-progress tab drag. It refers to the tab by its stable id because tabs can
/// be opened, closed, or moved (e.g. by a keyboard shortcut) during the drag.
pub(super) struct TabDrag {
    tab_id: u64,
    /// Pointer position relative to the dragged tab's top-left corner.
    grab_offset: Vec2,
    size: Vec2,
    /// Last known pointer position. egui briefly reports none when the pointer
    /// leaves the window, even though the button is still held.
    pointer: Pos2,
    /// Whether Settings was open when the drag started. Opening or closing it
    /// mid-drag cancels the drag.
    settings_open: bool,
}

/// What the user asked for on this frame. Collected while rendering and applied
/// afterwards, since rendering borrows the tab list. Targets are stored by
/// stable tab id so earlier mutations (such as reordering or detaching) cannot
/// shift later actions onto the wrong tab.
#[derive(Default)]
struct TabBarActions {
    select: Option<u64>,
    close: Option<u64>,
    detach: Option<u64>,
    /// `(tab_id, target_index)` where `target_index` is clamped to the live tab list.
    reorder: Option<(u64, usize)>,
    set_position: Option<TabBarPosition>,
    new_tab: bool,
    restore_tab: bool,
    open_settings: bool,
    toggle_settings: bool,
    open_about: bool,
    menu_dismissed_by_keyboard: bool,
}

struct TabItemResponse {
    tab: Response,
    close: Response,
}

pub(super) fn tab_item_id(tab_id: u64) -> Id {
    Id::new(("tab_item", tab_id))
}

fn vertical_width_range(window_width: f32) -> Rangef {
    let max = (window_width * MAX_VERTICAL_WINDOW_FRACTION)
        .clamp(MIN_VERTICAL_TAB_BAR_WIDTH, MAX_VERTICAL_TAB_BAR_WIDTH);
    Rangef::new(MIN_VERTICAL_TAB_BAR_WIDTH, max)
}

/// Returns the gap (`0..=spans.len()`) that `pos` falls into, where each tab's
/// midpoint separates the gap before it from the gap after it.
fn drop_gap(spans: &[Rangef], pos: f32) -> usize {
    spans.iter().filter(|span| pos > span.center()).count()
}

/// Converts a gap into the dragged tab's index after the move, or `None` when the
/// gap is adjacent to the tab and dropping there would change nothing.
fn reorder_target(from: usize, gap: usize) -> Option<usize> {
    let to = if gap > from { gap - 1 } else { gap };
    (to != from).then_some(to)
}

/// Signed auto-scroll speed in points per second: negative near the start of
/// `view`, positive near its end, growing as the pointer gets closer to the edge.
fn auto_scroll_speed(view: Rangef, pos: f32) -> f32 {
    let edge = AUTO_SCROLL_EDGE.min(view.span() / 3.0);
    if edge <= 0.0 {
        return 0.0;
    }
    let into_start = ((view.min + edge - pos) / edge).clamp(0.0, 1.0);
    let into_end = ((pos - (view.max - edge)) / edge).clamp(0.0, 1.0);
    (into_end - into_start) * AUTO_SCROLL_MAX_SPEED
}

impl TabBarPosition {
    /// Projects `rect` onto the axis along which tabs are laid out.
    fn main_span(self, rect: Rect) -> Rangef {
        if self.is_vertical() {
            rect.y_range()
        } else {
            rect.x_range()
        }
    }

    fn cross_span(self, rect: Rect) -> Rangef {
        if self.is_vertical() {
            rect.x_range()
        } else {
            rect.y_range()
        }
    }

    fn main_pos(self, pos: Pos2) -> f32 {
        if self.is_vertical() {
            pos.y
        } else {
            pos.x
        }
    }

    fn cross_pos(self, pos: Pos2) -> f32 {
        if self.is_vertical() {
            pos.x
        } else {
            pos.y
        }
    }
}

impl ContraApp {
    pub(super) fn is_tab_menu_open(&self, ctx: &egui::Context) -> bool {
        self.open_tab_menu_id.is_some_and(|id| is_open_for(ctx, id))
    }

    /// Reserves the tab bar's space while startup fonts are still loading, so the
    /// content area does not move once the real tab bar appears.
    pub(super) fn show_tab_bar_loading_chrome(&self, ctx: &egui::Context) {
        match self.settings.tab_bar_position {
            TabBarPosition::Top => {
                TopBottomPanel::top(HORIZONTAL_PANEL_ID).show(ctx, |ui| {
                    let h = ui.spacing().interact_size.y;
                    ui.allocate_space(egui::vec2(ui.available_width(), h));
                });
            }
            TabBarPosition::Left => {
                let range = vertical_width_range(ctx.content_rect().width());
                SidePanel::left(VERTICAL_PANEL_ID)
                    .resizable(false)
                    .exact_width(range.clamp(self.settings.vertical_tab_bar_width))
                    .show(ctx, |ui| {
                        ui.allocate_space(ui.available_size());
                    });
            }
        }
    }

    pub(super) fn show_tab_bar(&mut self, ctx: &egui::Context, palette: &Palette) {
        let position = self.settings.tab_bar_position;
        let enabled = !self.has_modal_open();
        let mut actions = TabBarActions::default();
        if enabled {
            lock_focus_if_open(ctx, self.open_tab_menu_id);
        }
        match position {
            TabBarPosition::Top => {
                TopBottomPanel::top(HORIZONTAL_PANEL_ID).show(ctx, |ui| {
                    ui.add_enabled_ui(enabled, |ui| {
                        self.show_horizontal_tab_bar(ui, palette, &mut actions);
                    });
                });
            }
            TabBarPosition::Left => {
                let range = vertical_width_range(ctx.content_rect().width());
                let panel_id = Id::new(VERTICAL_PANEL_ID);
                // The settings value is the source of truth for the width. Without
                // this, egui would keep a width clamped by a temporarily narrow
                // window even after the window grows back.
                ctx.data_mut(|d| d.remove::<PanelState>(panel_id));
                let panel = SidePanel::left(panel_id)
                    // The divider is outside the panel's contents, so disabling
                    // those does not stop it from being dragged behind a modal.
                    .resizable(enabled)
                    .default_width(self.settings.vertical_tab_bar_width)
                    .width_range(range)
                    .show(ctx, |ui| {
                        ui.add_enabled_ui(enabled, |ui| {
                            self.show_vertical_tab_bar(ui, palette, &mut actions);
                        });
                    });
                // "__resize" is how egui's `SidePanel` names its divider internally.
                let resizing = enabled && ctx.is_being_dragged(panel_id.with("__resize"));
                if resizing {
                    let width = range.clamp(panel.response.rect.width());
                    if width != self.settings.vertical_tab_bar_width {
                        self.settings.vertical_tab_bar_width = width;
                        self.tab_bar_width_dirty = true;
                    }
                } else if std::mem::take(&mut self.tab_bar_width_dirty) {
                    // Save once per resize rather than on every frame of the drag.
                    // Checking for the drag's absence, not for its release, also
                    // covers drags cut short by the compositor or a modal.
                    self.prefs_dirty = true;
                }
            }
        }
        self.apply_tab_bar_actions(ctx, actions);
    }

    fn show_horizontal_tab_bar(
        &mut self,
        ui: &mut Ui,
        palette: &Palette,
        actions: &mut TabBarActions,
    ) {
        // Allocate right-pinned controls (Settings, Update badge, and `+`)
        // first so opening many background tabs never pushes them off-screen.
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            self.show_settings_button(ui, actions);
            self.show_update_badge(ui, palette, actions);
            show_new_tab_button(ui, actions);
            ui.separator();
            let strip_width = ui.available_width().max(40.0);
            ui.allocate_ui_with_layout(
                egui::vec2(strip_width, ui.spacing().interact_size.y),
                Layout::left_to_right(Align::Center),
                |ui| {
                    // The scroll bar overlays the tabs and widens on hover, so keep
                    // it slim enough to leave them readable and clickable.
                    ui.spacing_mut().scroll.bar_width = 3.0;
                    self.show_tab_strip(ui, actions);
                },
            );
        });
    }

    fn show_vertical_tab_bar(
        &mut self,
        ui: &mut Ui,
        palette: &Palette,
        actions: &mut TabBarActions,
    ) {
        ui.add_space(4.0);
        show_new_tab_button(ui, actions);
        ui.separator();
        // Allocate the footer from the bottom up before the tab list, so a long
        // list scrolls instead of pushing the footer off-screen.
        ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
            ui.add_space(4.0);
            self.show_settings_button(ui, actions);
            self.show_update_badge(ui, palette, actions);
            ui.separator();
            ui.allocate_ui_with_layout(
                ui.available_size(),
                Layout::top_down(Align::Min),
                |ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    // Tab close buttons sit at the right edge, so give the floating
                    // scroll bar its own column instead of covering them.
                    let scroll = &mut ui.spacing_mut().scroll;
                    scroll.floating_allocated_width = scroll.bar_width;
                    self.show_tab_strip(ui, actions);
                },
            );
        });
    }

    fn show_settings_button(&self, ui: &mut Ui, actions: &mut TabBarActions) {
        let resp = ui
            .selectable_label(self.settings_dialog.open, "Settings")
            .on_hover_text(format!(
                "Open or close application settings ({SETTINGS_SHORTCUT_LABEL})"
            ));
        if resp.clicked() {
            consume_keyboard_activation(ui, &resp);
            actions.toggle_settings = true;
        }
    }

    fn show_update_badge(&self, ui: &mut Ui, palette: &Palette, actions: &mut TabBarActions) {
        let Some(badge) = self.update_manager.tab_bar_badge() else {
            return;
        };
        let (label, color, tooltip) = match badge {
            TabBarUpdateBadge::UpdateAvailable {
                current_short,
                remote_short,
            } => (
                "Update available",
                palette.status_modified,
                format!(
                    "New version available ({current_short} -> {remote_short}). Click to open About."
                ),
            ),
            TabBarUpdateBadge::Updating => (
                "Updating...",
                palette.status_modified,
                "In-app update is running. Click to view progress.".to_owned(),
            ),
            TabBarUpdateBadge::InstalledPendingRestart => (
                "Restart to update",
                palette.status_added,
                "Update installed. Restart contra to use the new version.".to_owned(),
            ),
        };
        let btn = Button::new(RichText::new(label).small().color(color))
            .stroke(egui::Stroke::new(1.0_f32, color.gamma_multiply(0.55)))
            .corner_radius(3.0);
        let resp = ui.add(btn).on_hover_text(tooltip);
        if resp.clicked() {
            consume_keyboard_activation(ui, &resp);
            actions.open_about = true;
        }
    }

    /// Renders the scrollable list of tabs in the current orientation.
    fn show_tab_strip(&mut self, ui: &mut Ui, actions: &mut TabBarActions) {
        let position = self.settings.tab_bar_position;
        let vertical = position.is_vertical();
        let bar_state = self
            .tabs
            .get(self.active)
            .map(|t| (t.id, self.active, position));
        let scroll_to_active = self.last_tab_bar_state != bar_state;
        self.last_tab_bar_state = bar_state;

        let scroll_area = if vertical {
            ScrollArea::vertical().auto_shrink(false)
        } else {
            ScrollArea::horizontal()
        };
        let was_dragging = self.tab_drag.is_some();
        self.refresh_tab_drag(ui);
        let mut tab_rects = Vec::with_capacity(self.tabs.len());
        let out = scroll_area
            .id_salt("tab_bar_scroll")
            .scroll_bar_visibility(
                egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded,
            )
            .show(ui, |ui| {
                let layout = if vertical {
                    Layout::top_down(Align::Min)
                } else {
                    Layout::left_to_right(Align::Center)
                };
                let size = if vertical {
                    egui::vec2(ui.available_width(), 0.0)
                } else {
                    egui::vec2(0.0, ui.spacing().interact_size.y)
                };
                ui.allocate_ui_with_layout(size, layout, |ui| {
                    self.show_tab_items(
                        ui,
                        scroll_to_active,
                        was_dragging,
                        &mut tab_rects,
                        actions,
                    );
                });
                if let Some(drag) = &self.tab_drag {
                    auto_scroll_during_drag(ui, position, drag.pointer, &tab_rects);
                }
            });
        self.finish_tab_drag_frame(ui, out.inner_rect, &tab_rects, actions);
    }

    /// `was_dragging` tells whether a tab drag was active when the frame started,
    /// even if it has just been cancelled. The input that ended it must not also
    /// count as a click, start another drag, or open a menu.
    fn show_tab_items(
        &mut self,
        ui: &mut Ui,
        scroll_to_active: bool,
        was_dragging: bool,
        tab_rects: &mut Vec<Rect>,
        actions: &mut TabBarActions,
    ) {
        let position = self.settings.tab_bar_position;
        let vertical = position.is_vertical();
        let dragged_tab = self.tab_drag.as_ref().map(|d| d.tab_id);
        let mut menu_tracker = RowMenuFrameTracker::default();
        for (i, entry) in self.tabs.iter().enumerate() {
            let selected = i == self.active;
            let item = show_tab_item(
                ui,
                tab_item_id(entry.id),
                &entry.kind.title(),
                selected,
                dragged_tab == Some(entry.id),
                vertical,
            );
            let TabItemResponse { tab, close } = &item;
            tab_rects.push(tab.rect);
            if selected && scroll_to_active {
                // Vertical tabs are usually already visible, and centering would
                // needlessly shift the list under the pointer on every click.
                tab.scroll_to_me((!vertical).then_some(Align::Center));
            }

            let menu_was_open = is_open_for(ui.ctx(), tab.id);
            // The tab holds keyboard focus while its menu is open, so Enter/Space
            // meant for a menu item is also reported as a click on the tab.
            let clicked = tab.clicked_by(egui::PointerButton::Primary)
                || (!was_dragging && tab.clicked() && !menu_was_open);
            // egui reports a long press as a drag even if the pointer stayed put,
            // which the user still means as a click if they release it on the tab.
            let long_pressed = !was_dragging
                && tab.drag_stopped_by(egui::PointerButton::Primary)
                && tab.contains_pointer();
            if clicked {
                consume_keyboard_activation(ui, tab);
            }
            if clicked || long_pressed {
                actions.select = Some(entry.id);
            }
            if !was_dragging && close.clicked() {
                consume_keyboard_activation(ui, close);
                actions.close = Some(entry.id);
            }
            if !was_dragging
                && self.tabs.len() > 1
                && tab.dragged_by(egui::PointerButton::Primary)
            {
                // egui also reports a drag once the button is held long enough, so
                // wait for real movement before treating it as one.
                if let Some((origin, pointer)) = pointer_travel_beyond_click(ui) {
                    self.tab_drag = Some(TabDrag {
                        tab_id: entry.id,
                        grab_offset: origin - tab.rect.min,
                        size: tab.rect.size(),
                        pointer,
                        settings_open: self.settings_dialog.open,
                    });
                }
            }

            if !was_dragging {
                let open_menu_at = (tab.has_focus()
                    && !menu_was_open
                    && ui.input_mut(crate::context_menu_shortcut_pressed))
                .then(|| row_menu_anchor(ui, tab.rect, 8.0));
                let menu_owner = tab.union(close.clone());
                let can_detach = self.tabs.len() > 1;
                let can_restore = !self.closed_tabs.is_empty();
                let outcome = show_context_menu(ui, &menu_owner, open_menu_at, |menu| {
                    if menu.add_button(
                        can_detach,
                        Button::new("Detach to new window").shortcut_text("Alt+Enter"),
                        None,
                        (!can_detach).then_some("Cannot detach the only tab in the main window"),
                    ) {
                        actions.detach = Some(entry.id);
                    }
                    if menu.button("Close tab") {
                        actions.close = Some(entry.id);
                    }
                    if menu.add_button(
                        can_restore,
                        Button::new("Restore closed tab").shortcut_text(RESTORE_TAB_SHORTCUT_LABEL),
                        None,
                        (!can_restore).then_some("No recently closed tabs"),
                    ) {
                        actions.restore_tab = true;
                    }
                    menu.separator();
                    let (label, target) = if vertical {
                        ("Show tabs horizontally", TabBarPosition::Top)
                    } else {
                        ("Show tabs vertically", TabBarPosition::Left)
                    };
                    if menu.button(label) {
                        actions.set_position = Some(target);
                    }
                    menu.separator();
                    if menu.add_button(
                        true,
                        Button::new("Settings").shortcut_text(SETTINGS_SHORTCUT_LABEL),
                        None,
                        None,
                    ) {
                        actions.open_settings = true;
                    }
                });
                actions.menu_dismissed_by_keyboard |= outcome.dismissed_by_keyboard();
                menu_tracker.record(outcome);
            }

            if !vertical {
                ui.separator();
            }
        }
        menu_tracker.finish(ui.ctx(), &mut self.open_tab_menu_id);
    }

    /// Updates an in-progress tab drag from this frame's input, before rendering
    /// anything that depends on it. Cancels the drag if it can no longer continue.
    fn refresh_tab_drag(&mut self, ui: &Ui) {
        let Some(mut drag) = self.tab_drag.take() else {
            return;
        };
        let ctx = ui.ctx();
        let focus_lost = ui.input(|i| {
            i.events
                .iter()
                .any(|e| matches!(e, egui::Event::WindowFocused(false)))
        });
        let interrupted = focus_lost
            || !ui.is_enabled()
            || self.settings_dialog.open != drag.settings_open
            || self.tabs.len() < 2
            || !self.tabs.iter().any(|t| t.id == drag.tab_id);
        // Consume Escape only when it is what cancels the drag. Then it does not
        // also reach the active tab (where it may clear a filter or selection), but
        // a modal that interrupted the drag still gets it.
        if interrupted || ui.input_mut(crate::escape_shortcut_pressed) {
            ctx.stop_dragging();
            return;
        }
        // Something else ended the drag, such as the compositor taking over the
        // pointer to move the window.
        if !ctx.is_being_dragged(tab_item_id(drag.tab_id)) && !tab_drag_released(ui, &drag) {
            return;
        }
        if let Some(pos) = ui.input(|i| i.pointer.interact_pos()) {
            drag.pointer = pos;
        }
        self.tab_drag = Some(drag);
    }

    /// Turns a released tab drag into a reorder action, or paints the feedback for
    /// one still in progress.
    fn finish_tab_drag_frame(
        &mut self,
        ui: &Ui,
        strip_rect: Rect,
        tab_rects: &[Rect],
        actions: &mut TabBarActions,
    ) {
        let Some(drag) = self.tab_drag.take() else {
            return;
        };
        let Some(from) = self.tabs.iter().position(|t| t.id == drag.tab_id) else {
            return;
        };
        let pointer = drag.pointer;
        let position = self.settings.tab_bar_position;
        let near_strip = is_near_strip(position, strip_rect, pointer);
        let view = position.main_span(strip_rect);
        let spans: Vec<Rangef> = tab_rects.iter().map(|r| position.main_span(*r)).collect();
        // Clamp to the visible part so tabs scrolled out of view are never targets.
        let gap = drop_gap(&spans, view.clamp(position.main_pos(pointer)));
        let target = near_strip.then(|| reorder_target(from, gap)).flatten();

        if tab_drag_released(ui, &drag) {
            actions.reorder = target.map(|to| (drag.tab_id, to));
            return;
        }

        ui.ctx().set_cursor_icon(CursorIcon::Grabbing);
        if target.is_some() {
            paint_drop_indicator(ui, position, strip_rect, &spans, gap);
        }
        paint_drag_ghost(ui, &drag, &self.tabs[from].kind.title());
        self.tab_drag = Some(drag);
    }

    fn apply_tab_bar_actions(&mut self, ctx: &egui::Context, actions: TabBarActions) {
        if self.allow_close {
            return;
        }
        let mut switched_tab = false;
        if let Some(tab_id) = actions.select {
            if let Some(idx) = self.tabs.iter().position(|t| t.id == tab_id) {
                if idx != self.active {
                    surrender_focus_and_popups(ctx);
                }
                self.active = idx;
                switched_tab = true;
            }
        }
        if !self.has_modal_open() {
            if actions.open_settings {
                self.open_settings_dialog(ctx);
                switched_tab = false;
            } else if actions.toggle_settings {
                self.toggle_settings_dialog(ctx);
                switched_tab = false;
            } else if actions.open_about {
                self.open_settings_about(ctx);
                switched_tab = false;
            }
        }
        if switched_tab {
            self.activate_current_tab(ctx);
        }
        let mut restore_focus = actions.menu_dismissed_by_keyboard;
        if let Some((tab_id, target_idx)) = actions.reorder {
            if let Some(from) = self.tabs.iter().position(|t| t.id == tab_id) {
                let to = target_idx.min(self.tabs.len().saturating_sub(1));
                if from != to {
                    self.move_tab(from, to);
                    // The tabs were already painted in their old order this frame.
                    ctx.request_repaint();
                    restore_focus = true;
                }
            }
        }
        if let Some(position) = actions.set_position {
            self.settings.tab_bar_position = position;
            restore_focus = true;
        }
        if let Some(tab_id) = actions.detach {
            if let Some(idx) = self.tabs.iter().position(|t| t.id == tab_id) {
                self.detach_tab(ctx, idx);
                restore_focus = false;
            }
        }
        if restore_focus && !self.settings_dialog.open {
            self.focus_active_file_tab();
        }
        if let Some(tab_id) = actions.close {
            if let Some(idx) = self.tabs.iter().position(|t| t.id == tab_id) {
                surrender_focus_and_popups(ctx);
                self.request_close_tab(ctx, idx);
            }
        }
        if actions.new_tab && !self.allow_close {
            surrender_focus_and_popups(ctx);
            self.push_launcher_tab();
        }
        if actions.restore_tab && !self.allow_close {
            self.restore_closed_tab(ctx, !self.has_modal_open());
        }
    }

    /// Moves the tab at `from` so that it ends up at index `to`, keeping the same
    /// tab active.
    pub(super) fn move_tab(&mut self, from: usize, to: usize) {
        if from >= self.tabs.len() || to >= self.tabs.len() || from == to {
            return;
        }
        let moved_id = self.tabs[from].id;
        let anchor_id = self.tabs[to].id;
        let active_id = self.tabs.get(self.active).map(|t| t.id);
        let entry = self.tabs.remove(from);
        self.tabs.insert(to, entry);
        if let Some(idx) = self.tabs.iter().position(|t| Some(t.id) == active_id) {
            self.active = idx;
        }
        self.move_tab_in_order(moved_id, anchor_id, from < to);
        self.debug_assert_tab_order_invariant();
    }
}

/// Consumes the activation key after a keyboard-triggered button click so
/// `apply_tab_bar_actions` surrendering focus before `CentralPanel` cannot let
/// the same `Enter` double-fire in a newly focused `Launcher` or `RepoTopTab`.
fn consume_keyboard_activation(ui: &Ui, resp: &egui::Response) {
    if resp.clicked() && !resp.clicked_by(egui::PointerButton::Primary) {
        const ACTIVATE: &[(egui::Modifiers, egui::Key, ())] = &[
            (egui::Modifiers::NONE, egui::Key::Enter, ()),
            (egui::Modifiers::SHIFT, egui::Key::Enter, ()),
            (egui::Modifiers::NONE, egui::Key::Space, ()),
        ];
        let _ = ui.input_mut(|i| crate::consume_exact_binding(i, ACTIVATE));
    }
}

fn show_new_tab_button(ui: &mut Ui, actions: &mut TabBarActions) {
    let resp = ui.button("+").on_hover_text("New comparison (Ctrl+N)");
    if resp.clicked() {
        consume_keyboard_activation(ui, &resp);
        actions.new_tab = true;
    }
}

fn tab_drag_released(ui: &Ui, drag: &TabDrag) -> bool {
    ui.ctx().drag_stopped_id() == Some(tab_item_id(drag.tab_id))
        && ui.input(|i| i.pointer.primary_released())
}

/// Whether `pointer` is close enough to the tab strip, measured across it, for a
/// dragged tab to be dropped there.
fn is_near_strip(position: TabBarPosition, strip_rect: Rect, pointer: Pos2) -> bool {
    position
        .cross_span(strip_rect)
        .expand(DRAG_CROSS_AXIS_TOLERANCE)
        .contains(position.cross_pos(pointer))
}

/// Returns the press and current positions of a held pointer once it has moved
/// further than egui allows for a click.
fn pointer_travel_beyond_click(ui: &Ui) -> Option<(Pos2, Pos2)> {
    let max_dist = ui.ctx().options(|o| o.input_options.max_click_dist);
    ui.input(|i| i.pointer.press_origin().zip(i.pointer.interact_pos()))
        .filter(|(origin, pos)| origin.distance(*pos) > max_dist)
}

fn title_galley(ui: &Ui, title: &str, max_width: f32) -> Arc<egui::Galley> {
    WidgetText::from(title).into_galley(
        ui,
        Some(TextWrapMode::Truncate),
        max_width,
        TextStyle::Button,
    )
}

/// Renders one tab: a clickable, draggable title with a close button inside its
/// right edge. Horizontal tabs fit their title; vertical tabs fill the row and
/// truncate it.
fn show_tab_item(
    ui: &mut Ui,
    id: Id,
    title: &str,
    selected: bool,
    dragged: bool,
    vertical: bool,
) -> TabItemResponse {
    let padding = ui.spacing().button_padding;
    let gap = 4.0;
    let chrome_width = padding.x * 2.0 + gap + CLOSE_BUTTON_SIZE;
    let max_title_width = if vertical {
        (ui.available_width() - chrome_width).max(0.0)
    } else {
        f32::INFINITY
    };
    let galley = title_galley(ui, title, max_title_width);
    let width = if vertical {
        ui.available_width()
    } else {
        galley.size().x + chrome_width
    };
    let height = (galley.size().y + padding.y * 2.0)
        .max(ui.spacing().interact_size.y)
        .max(CLOSE_BUTTON_SIZE);
    let (_, rect) = ui.allocate_space(egui::vec2(width, height));
    let mut tab = ui.interact(rect, id, Sense::click_and_drag());
    let close_rect = Rect::from_center_size(
        egui::pos2(rect.right() - padding.x - CLOSE_BUTTON_SIZE / 2.0, rect.center().y),
        Vec2::splat(CLOSE_BUTTON_SIZE),
    )
    .round_ui();
    // Sensing drags here keeps a drag that starts on the close button from
    // falling through to the tab underneath.
    let close = ui.interact(close_rect, id.with("close"), Sense::click_and_drag());

    tab.widget_info(|| {
        WidgetInfo::selected(WidgetType::SelectableLabel, ui.is_enabled(), selected, title)
    });
    close.widget_info(|| WidgetInfo::labeled(WidgetType::Button, ui.is_enabled(), "Close tab"));

    if ui.is_rect_visible(rect) {
        let mut painter = ui.painter().clone();
        if dragged {
            painter.multiply_opacity(0.45);
        }
        let visuals = ui.style().interact_selectable(&tab, selected);
        if selected || tab.hovered() || close.hovered() || tab.has_focus() {
            painter.rect(
                rect,
                visuals.corner_radius,
                visuals.weak_bg_fill,
                visuals.bg_stroke,
                egui::StrokeKind::Inside,
            );
        }
        if selected && vertical {
            let accent = Rect::from_min_size(rect.min, egui::vec2(3.0, rect.height()));
            painter.rect_filled(accent, 1.0, ui.visuals().selection.stroke.color);
        }
        let title_pos = egui::pos2(
            rect.left() + padding.x,
            rect.center().y - galley.size().y / 2.0,
        );
        painter.galley(title_pos, galley.clone(), visuals.text_color());

        let close_visuals = ui.style().interact(&close);
        if close.hovered() || close.has_focus() {
            painter.rect_filled(close_rect, 3.0, close_visuals.bg_fill);
        }
        painter.text(
            close_rect.center(),
            Align2::CENTER_CENTER,
            "×",
            TextStyle::Button.resolve(ui.style()),
            close_visuals.text_color(),
        );
    }

    if galley.elided {
        tab = tab.on_hover_text(title);
    }
    let close = close.on_hover_text("Close tab (Ctrl+W)");
    TabItemResponse { tab, close }
}

/// Scrolls the strip while a dragged tab is held near either end of it.
fn auto_scroll_during_drag(ui: &Ui, position: TabBarPosition, pointer: Pos2, tab_rects: &[Rect]) {
    let (Some(first), Some(last)) = (tab_rects.first(), tab_rects.last()) else {
        return;
    };
    if !is_near_strip(position, ui.clip_rect(), pointer) {
        return;
    }
    let view = position.main_span(ui.clip_rect());
    let speed = auto_scroll_speed(view, position.main_pos(pointer));
    let has_more = if speed < 0.0 {
        position.main_span(*first).min < view.min
    } else {
        position.main_span(*last).max > view.max
    };
    if speed == 0.0 || !has_more {
        return;
    }
    let step = -speed * ui.input(|i| i.stable_dt.min(0.1));
    let delta = if position.is_vertical() {
        egui::vec2(0.0, step)
    } else {
        egui::vec2(step, 0.0)
    };
    ui.scroll_with_delta_animation(delta, egui::style::ScrollAnimation::none());
    ui.ctx().request_repaint();
}

/// Paints the line marking where the dragged tab will be inserted.
fn paint_drop_indicator(
    ui: &Ui,
    position: TabBarPosition,
    strip_rect: Rect,
    spans: &[Rangef],
    gap: usize,
) {
    let before = gap.checked_sub(1).and_then(|i| spans.get(i));
    let at = match (before, spans.get(gap)) {
        (Some(prev), Some(next)) => (prev.max + next.min) / 2.0,
        (Some(prev), None) => prev.max + 1.0,
        (None, Some(next)) => next.min - 1.0,
        (None, None) => return,
    };
    // Keep the line visible at the ends, where it would fall just outside.
    let view = position.main_span(strip_rect);
    let at = at.clamp(view.min + 1.0, (view.max - 1.0).max(view.min + 1.0));
    let stroke = egui::Stroke::new(2.0_f32, ui.visuals().selection.stroke.color);
    let painter = ui.ctx().layer_painter(egui::LayerId::new(
        egui::Order::Tooltip,
        Id::new("tab_drop_indicator"),
    ));
    if position.is_vertical() {
        painter.hline(strip_rect.x_range(), at, stroke);
    } else {
        painter.vline(at, strip_rect.y_range(), stroke);
    }
}

/// Paints a translucent copy of the dragged tab under the pointer.
fn paint_drag_ghost(ui: &Ui, drag: &TabDrag, title: &str) {
    let rect = Rect::from_min_size(drag.pointer - drag.grab_offset, drag.size);
    let mut painter = ui.ctx().layer_painter(egui::LayerId::new(
        egui::Order::Tooltip,
        Id::new("tab_drag_ghost"),
    ));
    painter.set_opacity(0.85);
    let visuals = ui.visuals().widgets.active;
    painter.rect(
        rect,
        visuals.corner_radius,
        ui.visuals().window_fill,
        visuals.bg_stroke,
        egui::StrokeKind::Inside,
    );
    let padding = ui.spacing().button_padding;
    let galley = title_galley(ui, title, (rect.width() - padding.x * 2.0).max(0.0));
    let title_pos = egui::pos2(
        rect.left() + padding.x,
        rect.center().y - galley.size().y / 2.0,
    );
    painter.galley(title_pos, galley, ui.visuals().text_color());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drop_gap_splits_at_tab_midpoints_for_uneven_widths() {
        let spans = [
            Rangef::new(0.0, 200.0),
            Rangef::new(210.0, 230.0),
            Rangef::new(240.0, 340.0),
        ];
        assert_eq!(drop_gap(&spans, -50.0), 0);
        assert_eq!(drop_gap(&spans, 99.0), 0);
        assert_eq!(drop_gap(&spans, 101.0), 1);
        assert_eq!(drop_gap(&spans, 221.0), 2);
        assert_eq!(drop_gap(&spans, 1000.0), 3);
        assert_eq!(drop_gap(&[], 10.0), 0);
    }

    #[test]
    fn reorder_target_accounts_for_the_removed_tab() {
        // Both gaps touching the dragged tab leave the order unchanged.
        assert_eq!(reorder_target(1, 1), None);
        assert_eq!(reorder_target(1, 2), None);
        assert_eq!(reorder_target(1, 0), Some(0));
        assert_eq!(reorder_target(1, 3), Some(2));
        assert_eq!(reorder_target(0, 3), Some(2));
        assert_eq!(reorder_target(2, 0), Some(0));
    }

    #[test]
    fn auto_scroll_speed_ramps_up_only_near_the_edges() {
        let view = Rangef::new(100.0, 500.0);
        assert_eq!(auto_scroll_speed(view, 300.0), 0.0);
        assert_eq!(auto_scroll_speed(view, 100.0), -AUTO_SCROLL_MAX_SPEED);
        assert_eq!(auto_scroll_speed(view, 900.0), AUTO_SCROLL_MAX_SPEED);
        let partial = auto_scroll_speed(view, 500.0 - AUTO_SCROLL_EDGE / 2.0);
        assert!(partial > 0.0 && partial < AUTO_SCROLL_MAX_SPEED);
        assert_eq!(auto_scroll_speed(Rangef::new(5.0, 5.0), 5.0), 0.0);
    }

    #[test]
    fn vertical_width_range_leaves_room_for_content_in_narrow_windows() {
        assert_eq!(vertical_width_range(2000.0).max, MAX_VERTICAL_TAB_BAR_WIDTH);
        assert_eq!(vertical_width_range(640.0).max, 256.0);
        assert_eq!(vertical_width_range(100.0).max, MIN_VERTICAL_TAB_BAR_WIDTH);
    }

    #[test]
    fn apply_tab_bar_actions_resolves_ids_across_reorder_and_close() {
        use super::super::LaunchTarget;
        use crate::settings::{LoadedSettings, Settings};

        let ctx = egui::Context::default();
        let make_app = || {
            let loaded = LoadedSettings {
                settings: Settings::default(),
                load_failed: true,
            };
            let mut app = ContraApp::new(&ctx, LaunchTarget::Empty, loaded, 1.0);
            app.push_launcher_tab();
            app.push_launcher_tab();
            app.active = 0;
            app
        };

        // Reordering `a` to the end and closing `a` in the same batch closes `a`
        // at its new index rather than the tab that shifted into index 0.
        let mut app = make_app();
        let [a, b, c] = [app.tabs[0].id, app.tabs[1].id, app.tabs[2].id];
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            app.apply_tab_bar_actions(
                ctx,
                TabBarActions {
                    reorder: Some((a, 2)),
                    close: Some(a),
                    ..Default::default()
                },
            );
        });
        assert_eq!(app.tabs.iter().map(|t| t.id).collect::<Vec<_>>(), vec![b, c]);

        // Reordering `a` past `b` and closing `b` closes `b` rather than `c`.
        let mut app = make_app();
        let [a, b, c] = [app.tabs[0].id, app.tabs[1].id, app.tabs[2].id];
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            app.apply_tab_bar_actions(
                ctx,
                TabBarActions {
                    reorder: Some((a, 2)),
                    close: Some(b),
                    ..Default::default()
                },
            );
        });
        assert_eq!(app.tabs.iter().map(|t| t.id).collect::<Vec<_>>(), vec![c, a]);
    }
}
