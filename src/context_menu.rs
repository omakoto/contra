// The shared context menu opens at arbitrary anchors for rows that never call
// `Response::context_menu`, and drives its own open/close state. That state lives in
// `egui::menu`, which egui deprecates in favor of `egui::Popup`.
#![allow(deprecated)]

use eframe::egui::{
    self, menu, Button, EventFilter, Id, Key, Modifiers, Pos2, Response, Ui, Vec2, WidgetText,
};

const CONTEXT_MENU_BAR_ID: &str = "contra::context_menu";
const CONTEXT_MENU_KB_STATE_ID: &str = "contra::context_menu_kb_state";

/// Scopes context-menu state to the active viewport so menus in separate
/// detached windows never collide or ghost-reopen across viewports.
fn bar_state_id(ctx: &egui::Context) -> Id {
    Id::new((CONTEXT_MENU_BAR_ID, ctx.viewport_id()))
}

fn kb_state_id(ctx: &egui::Context) -> Id {
    Id::new((CONTEXT_MENU_KB_STATE_ID, ctx.viewport_id()))
}

const MENU_FOCUS_LOCK_FILTER: EventFilter = EventFilter {
    tab: true,
    vertical_arrows: true,
    horizontal_arrows: true,
    escape: false,
};

#[derive(Clone, Default)]
struct KeyboardMenuState {
    owner_id: Option<Id>,
    focused_index: Option<usize>,
    enabled_count: usize,
}

#[derive(Clone, Copy)]
enum MenuNavKey {
    Next,
    Prev,
    First,
    Last,
    NoOp,
}

/// Tracks a keyboard-triggered (`F10`) context menu request across at most one
/// follow-up frame when the selected row must first scroll into `ScrollArea::show_rows`.
#[derive(Clone, Copy, Debug, Default)]
pub struct PendingKeyboardMenu {
    state: Option<(usize, u8)>,
}

impl PendingKeyboardMenu {
    pub fn request(&mut self, row_idx: usize) {
        self.state = Some((row_idx, 1));
    }

    pub fn clear(&mut self) {
        self.state = None;
    }

    pub fn row_idx(&self) -> Option<usize> {
        self.state.map(|(idx, _)| idx)
    }

    pub fn retain_if(&mut self, valid: impl FnOnce(usize) -> bool) {
        if self.state.is_some_and(|(idx, _)| !valid(idx)) {
            self.state = None;
        }
    }

    pub fn take_if_matches(&mut self, row_pos: usize) -> bool {
        if self.state.is_some_and(|(idx, _)| idx == row_pos) {
            self.state = None;
            true
        } else {
            false
        }
    }

    /// Consumes a retry if the target row was not rendered on this frame (e.g.
    /// while scrolling into view), clearing once the retry budget is spent so an
    /// unreachable row can never spin `request_repaint()` indefinitely.
    pub fn finish_frame(&mut self, ctx: &egui::Context) {
        if let Some((idx, retries_left)) = self.state {
            if retries_left > 0 {
                self.state = Some((idx, retries_left - 1));
                ctx.request_repaint();
            } else {
                self.state = None;
            }
        }
    }
}

/// Outcome of rendering a widget's context menu on the current frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContextMenuOutcome {
    /// Menu is not open on this widget.
    Closed,
    /// Menu was open on this widget and closed on this frame.
    JustClosed { id: Id, by_keyboard: bool },
    /// Menu is currently open on this widget.
    Open(Id),
}

impl ContextMenuOutcome {
    pub fn is_open(self) -> bool {
        matches!(self, Self::Open(_))
    }

    pub fn dismissed_by_keyboard(self) -> bool {
        matches!(self, Self::JustClosed { by_keyboard: true, .. })
    }
}

/// Aggregates [`ContextMenuOutcome`] across virtualized list/tree rows in a frame
/// so stale open context menus are closed when their owning row is no longer
/// rendered (scrolled out of view, filtered out, or removed by a refresh/swap),
/// and surrenders temporary egui row focus once a row menu closes.
#[derive(Default)]
pub struct RowMenuFrameTracker {
    outcome: Option<ContextMenuOutcome>,
}

impl RowMenuFrameTracker {
    pub fn record(&mut self, outcome: ContextMenuOutcome) {
        match outcome {
            ContextMenuOutcome::Closed => {}
            ContextMenuOutcome::JustClosed { .. } => {
                if !matches!(self.outcome, Some(ContextMenuOutcome::Open(_))) {
                    self.outcome = Some(outcome);
                }
            }
            ContextMenuOutcome::Open(_) => {
                self.outcome = Some(outcome);
            }
        }
    }

    pub fn finish(self, ctx: &egui::Context, tracked_id: &mut Option<Id>) {
        match self.outcome {
            Some(ContextMenuOutcome::Open(id)) => {
                *tracked_id = Some(id);
            }
            Some(ContextMenuOutcome::JustClosed { id, .. }) => {
                surrender_focus_if_focused(ctx, id);
                *tracked_id = None;
            }
            Some(ContextMenuOutcome::Closed) | None => {
                if let Some(stale_id) = tracked_id.take() {
                    close_if_owner(ctx, stale_id);
                }
            }
        }
    }
}

/// Wrapper passed to context menu builders that renders standard egui menu buttons
/// while providing keyboard navigation (`ArrowUp`/`ArrowDown`/`Tab`/`Home`/`End`)
/// and activation (`Enter`/`Space`) across enabled items.
pub struct ContextMenuUi<'a> {
    ui: &'a mut Ui,
    focused_index: Option<usize>,
    activate_focused: bool,
    pointer_moved: bool,
    enabled_count: usize,
    hovered_enabled_idx: Option<usize>,
    hovered_disabled: bool,
    activated_by_keyboard: bool,
}

impl<'a> ContextMenuUi<'a> {
    pub fn button(&mut self, label: impl Into<WidgetText>) -> bool {
        self.add_button(true, Button::new(label), None, None)
    }

    pub fn add_button(
        &mut self,
        enabled: bool,
        mut button: Button<'_>,
        hover_tip: Option<&str>,
        disabled_tip: Option<&str>,
    ) -> bool {
        let enabled_idx = if enabled {
            let idx = self.enabled_count;
            self.enabled_count += 1;
            Some(idx)
        } else {
            None
        };

        if enabled_idx.is_some() && enabled_idx == self.focused_index {
            let hovered = self.ui.visuals().widgets.hovered;
            button = button.fill(hovered.weak_bg_fill).stroke(hovered.bg_stroke);
        }

        let mut resp = self.ui.add_enabled(enabled, button);
        if let Some(tip) = hover_tip {
            resp = resp.on_hover_text(tip);
        }
        if let Some(tip) = disabled_tip {
            resp = resp.on_disabled_hover_text(tip);
        }

        if self.pointer_moved {
            if let Some(idx) = enabled_idx {
                if resp.hovered() {
                    self.hovered_enabled_idx = Some(idx);
                }
            } else if resp.contains_pointer() {
                self.hovered_disabled = true;
            }
        }

        let keyboard_activated =
            self.activate_focused && enabled_idx.is_some() && enabled_idx == self.focused_index;
        if resp.clicked() || keyboard_activated {
            self.activated_by_keyboard |= keyboard_activated;
            self.ui.close();
            return true;
        }
        false
    }

    pub fn separator(&mut self) {
        self.ui.separator();
    }
}

/// Returns `true` if Contra's shared context menu is currently open for `owner_id`.
pub fn is_open_for(ctx: &egui::Context, owner_id: Id) -> bool {
    let bar_state = menu::BarState::load(ctx, bar_state_id(ctx));
    bar_state.as_ref().is_some_and(|root| root.id == owner_id)
}

/// Keeps keyboard focus locked on `open_owner_id` before toolbar widgets render so
/// `Enter`/`Space` or arrow keys inside an open row context menu never interact
/// with toolbar buttons or checkboxes behind the menu.
pub fn lock_focus_if_open(ctx: &egui::Context, open_owner_id: Option<Id>) {
    let Some(owner_id) = open_owner_id else {
        return;
    };
    if !is_open_for(ctx, owner_id) {
        return;
    }
    lock_menu_focus(ctx, owner_id);
}

/// Closes any tracked context menu when row rendering is skipped (e.g. error or empty view).
pub fn clear_open_context_menu(ctx: &egui::Context, tracked_id: &mut Option<Id>) {
    RowMenuFrameTracker::default().finish(ctx, tracked_id);
}

/// Closes whichever Contra context menu is currently open (if any), clearing its
/// keyboard navigation state and surrendering temporary focus held by its owner.
pub fn close_any(ctx: &egui::Context) {
    let bar_id = bar_state_id(ctx);
    let mut bar_state = menu::BarState::load(ctx, bar_id);
    if let Some(owner_id) = bar_state.as_ref().map(|root| root.id) {
        menu::MenuRoot::handle_menu_response(&mut bar_state, menu::MenuResponse::Close);
        bar_state.store(ctx, bar_id);
        clear_kb_state(ctx, owner_id);
        surrender_focus_if_focused(ctx, owner_id);
        ctx.request_repaint();
    }
}

/// Renders and manages a widget's context menu, supporting both secondary-click
/// (right-click) and programmatic keyboard opening (`F10`) at `open_at`.
///
/// - When `ui` is disabled (e.g. while a modal overlays the view), any open menu
///   is closed cleanly so it does not reopen after the modal is dismissed.
/// - While open, `ArrowUp`/`ArrowDown`/`Tab`/`Shift+Tab`/`Home`/`End` navigate
///   enabled items with wrapping, `Enter`/`Space` activates the focused item, and
///   `Escape` or `F10` dismisses the menu while consuming the key.
pub fn show_context_menu(
    ui: &Ui,
    resp: &Response,
    open_at: Option<Pos2>,
    add_contents: impl FnOnce(&mut ContextMenuUi<'_>),
) -> ContextMenuOutcome {
    let ctx = ui.ctx();
    let bar_id = bar_state_id(ctx);
    let mut bar_state = menu::BarState::load(ctx, bar_id);
    let menu_was_open = bar_state.as_ref().is_some_and(|root| root.id == resp.id);

    if !ui.is_enabled() {
        if menu_was_open {
            menu::MenuRoot::handle_menu_response(&mut bar_state, menu::MenuResponse::Close);
            bar_state.store(ctx, bar_id);
            clear_kb_state(ctx, resp.id);
            surrender_focus_if_focused(ctx, resp.id);
            ctx.request_repaint();
            return ContextMenuOutcome::JustClosed {
                id: resp.id,
                by_keyboard: false,
            };
        }
        return ContextMenuOutcome::Closed;
    }

    let mut opened_by_keyboard = false;
    let mut closed_by_toggle_key = false;

    if let Some(pos) = open_at {
        let clamped = clamp_anchor_to_screen(ctx, pos);
        menu::MenuRoot::handle_menu_response(
            &mut bar_state,
            menu::MenuResponse::Create(clamped, resp.id),
        );
        opened_by_keyboard = true;
    } else if menu_was_open && ui.input_mut(crate::context_menu_shortcut_pressed) {
        menu::MenuRoot::handle_menu_response(&mut bar_state, menu::MenuResponse::Close);
        closed_by_toggle_key = true;
    } else {
        context_click_interaction_without_focus(resp, &mut bar_state);
    }

    let is_target_open = bar_state.as_ref().is_some_and(|root| root.id == resp.id);
    let mut activated_by_keyboard = false;

    if is_target_open {
        activated_by_keyboard = show_open_menu_popup(
            ui,
            resp,
            &mut bar_state,
            menu_was_open,
            opened_by_keyboard,
            add_contents,
        );
    } else if menu_was_open {
        clear_kb_state(ctx, resp.id);
    }

    let menu_is_open = bar_state.as_ref().is_some_and(|root| root.id == resp.id);
    bar_state.store(ctx, bar_id);

    if menu_is_open {
        ContextMenuOutcome::Open(resp.id)
    } else if menu_was_open {
        let dismissed_by_escape = !closed_by_toggle_key
            && !activated_by_keyboard
            && ui.input_mut(crate::escape_shortcut_pressed);
        ContextMenuOutcome::JustClosed {
            id: resp.id,
            by_keyboard: closed_by_toggle_key || dismissed_by_escape || activated_by_keyboard,
        }
    } else {
        ContextMenuOutcome::Closed
    }
}

/// Computes a global-space context menu anchor just below `rect` within `ui`'s
/// visible clip rect so horizontally scrolled lists keep the menu on-screen.
pub fn row_menu_anchor(ui: &Ui, rect: egui::Rect, x_offset: f32) -> Pos2 {
    let clip = ui.clip_rect();
    // Guard against inverted or empty clip rects (e.g. `Rect::NOTHING`), where
    // `min > max` would panic `f32::clamp` on `y` or produce non-finite/out-of-rect `x`.
    let local_x = if clip.min.x <= clip.max.x {
        let visible_left = rect.min.x.max(clip.min.x);
        let visible_right = rect.max.x.min(clip.max.x);
        (visible_left + x_offset).min((visible_right - 16.0).max(visible_left))
    } else {
        (rect.min.x + x_offset).min((rect.max.x - 16.0).max(rect.min.x))
    };
    let local_y = if clip.min.y <= clip.max.y {
        rect.max.y.clamp(clip.min.y, clip.max.y)
    } else {
        rect.max.y
    };
    let local = Pos2::new(local_x, local_y);
    let to_global = ui
        .ctx()
        .layer_transform_to_global(ui.layer_id())
        .unwrap_or_default();
    to_global * local
}

fn show_open_menu_popup(
    ui: &Ui,
    resp: &Response,
    bar_state: &mut menu::BarState,
    menu_was_open: bool,
    opened_by_keyboard: bool,
    add_contents: impl FnOnce(&mut ContextMenuUi<'_>),
) -> bool {
    let ctx = ui.ctx();
    let kb_id = kb_state_id(ctx);
    let mut kb = ctx.data_mut(|d| d.get_temp::<KeyboardMenuState>(kb_id).unwrap_or_default());
    let fresh_open = !menu_was_open || opened_by_keyboard || kb.owner_id != Some(resp.id);
    if fresh_open {
        kb = KeyboardMenuState {
            owner_id: Some(resp.id),
            focused_index: opened_by_keyboard.then_some(0),
            enabled_count: 0,
        };
    }

    let activate_focused = if !fresh_open {
        handle_menu_keyboard_input(ui, &mut kb)
    } else {
        false
    };

    let pointer_moved = ui.input(|i| i.pointer.delta() != Vec2::ZERO);
    let mut enabled_count = 0usize;
    let mut hovered_enabled_idx = None;
    let mut hovered_disabled = false;
    let mut activated_by_keyboard = false;

    bar_state.show(resp, |menu_ui| {
        let mut cm_ui = ContextMenuUi {
            ui: menu_ui,
            focused_index: kb.focused_index,
            activate_focused,
            pointer_moved,
            enabled_count: 0,
            hovered_enabled_idx: None,
            hovered_disabled: false,
            activated_by_keyboard: false,
        };
        add_contents(&mut cm_ui);
        enabled_count = cm_ui.enabled_count;
        hovered_enabled_idx = cm_ui.hovered_enabled_idx;
        hovered_disabled = cm_ui.hovered_disabled;
        activated_by_keyboard = cm_ui.activated_by_keyboard;
    });

    kb.enabled_count = enabled_count;
    if let Some(idx) = hovered_enabled_idx {
        kb.focused_index = Some(idx);
    } else if hovered_disabled {
        kb.focused_index = None;
    }
    kb.focused_index = if enabled_count == 0 {
        None
    } else {
        kb.focused_index.map(|i| i.min(enabled_count - 1))
    };

    let still_open = bar_state.as_ref().is_some_and(|root| root.id == resp.id);
    if still_open {
        ctx.data_mut(|d| d.insert_temp(kb_id, kb));
        lock_menu_focus(ctx, resp.id);
        if fresh_open {
            // Schedule a follow-up pass so focus lock filter activates once
            // `had_focus_last_frame(resp.id)` becomes true.
            ctx.request_repaint();
        }
    } else {
        clear_kb_state(ctx, resp.id);
    }
    activated_by_keyboard
}

fn handle_menu_keyboard_input(ui: &Ui, kb: &mut KeyboardMenuState) -> bool {
    const NONE: Modifiers = Modifiers::NONE;
    const SHIFT: Modifiers = Modifiers::SHIFT;
    const NAV_BINDINGS: &[(Modifiers, Key, MenuNavKey)] = &[
        (NONE, Key::ArrowDown, MenuNavKey::Next),
        (NONE, Key::Tab, MenuNavKey::Next),
        (NONE, Key::ArrowUp, MenuNavKey::Prev),
        (SHIFT, Key::Tab, MenuNavKey::Prev),
        (NONE, Key::Home, MenuNavKey::First),
        (NONE, Key::End, MenuNavKey::Last),
        (NONE, Key::ArrowLeft, MenuNavKey::NoOp),
        (NONE, Key::ArrowRight, MenuNavKey::NoOp),
    ];
    if let Some(nav) = ui.input_mut(|i| crate::consume_exact_binding(i, NAV_BINDINGS)) {
        kb.focused_index = step_menu_focus(kb.focused_index, kb.enabled_count, nav);
    }
    const ACTIVATE_BINDINGS: &[(Modifiers, Key, ())] = &[
        (NONE, Key::Enter, ()),
        (NONE, Key::Space, ()),
    ];
    let pressed = ui.input_mut(|i| crate::consume_exact_binding(i, ACTIVATE_BINDINGS).is_some());
    pressed && kb.focused_index.is_some()
}

fn step_menu_focus(current: Option<usize>, count: usize, nav: MenuNavKey) -> Option<usize> {
    if count == 0 {
        return None;
    }
    match nav {
        MenuNavKey::Next => Some(current.map_or(0, |i| (i + 1) % count)),
        MenuNavKey::Prev => Some(current.map_or(count - 1, |i| (i + count - 1) % count)),
        MenuNavKey::First => Some(0),
        MenuNavKey::Last => Some(count - 1),
        MenuNavKey::NoOp => current.map(|i| i.min(count - 1)),
    }
}

fn clamp_anchor_to_screen(ctx: &egui::Context, pos: Pos2) -> Pos2 {
    let bounds = ctx.content_rect().shrink(4.0);
    if bounds.is_positive() {
        bounds.clamp(pos)
    } else {
        pos
    }
}

/// Handles secondary-click open and outside-click dismissal without calling
/// `resp.interact(Sense::click())`, so non-focusable `Sense::CLICK` row widgets
/// stay out of egui's Tab focus order.
fn context_click_interaction_without_focus(
    resp: &Response,
    bar_state: &mut menu::MenuRootManager,
) {
    let owned_resp;
    let resp = if resp.sense.senses_click() {
        resp
    } else {
        owned_resp = resp.interact(egui::Sense::CLICK);
        &owned_resp
    };
    let hovered = resp.hovered();
    let secondary_clicked = resp.secondary_clicked();
    let menu_response = resp.ctx.input(|input| {
        let pointer = &input.pointer;
        if let Some(pos) = pointer.interact_pos() {
            let mut in_old_menu = false;
            let mut destroy = false;
            if let Some(root) = bar_state.as_ref() {
                in_old_menu = root.menu_state.read().area_contains(pos);
                destroy = !in_old_menu && pointer.any_pressed() && root.id == resp.id;
            }
            if !in_old_menu {
                if hovered && secondary_clicked {
                    return menu::MenuResponse::Create(pos, resp.id);
                } else if destroy || (hovered && pointer.primary_down()) {
                    return menu::MenuResponse::Close;
                }
            }
        }
        menu::MenuResponse::Stay
    });
    menu::MenuRoot::handle_menu_response(bar_state, menu_response);
}

fn lock_menu_focus(ctx: &egui::Context, owner_id: Id) {
    ctx.memory_mut(|m| {
        if m.focused() != Some(owner_id) {
            m.request_focus(owner_id);
        }
        m.set_focus_lock_filter(owner_id, MENU_FOCUS_LOCK_FILTER);
    });
}

fn surrender_focus_if_focused(ctx: &egui::Context, owner_id: Id) {
    ctx.memory_mut(|m| {
        if m.focused() == Some(owner_id) {
            m.surrender_focus(owner_id);
        }
    });
}

fn close_if_owner(ctx: &egui::Context, stale_id: Id) {
    let bar_id = bar_state_id(ctx);
    let mut bar_state = menu::BarState::load(ctx, bar_id);
    if bar_state.as_ref().is_some_and(|root| root.id == stale_id) {
        menu::MenuRoot::handle_menu_response(&mut bar_state, menu::MenuResponse::Close);
        bar_state.store(ctx, bar_id);
        ctx.request_repaint();
    }
    // Always clear stale keyboard state and surrender temporary focus held by
    // `stale_id` so neither leaks if another widget already cleared `bar_state`;
    // both helpers match strictly on `stale_id` and leave a new owner intact.
    clear_kb_state(ctx, stale_id);
    surrender_focus_if_focused(ctx, stale_id);
}

fn clear_kb_state(ctx: &egui::Context, owner_id: Id) {
    let kb_id = kb_state_id(ctx);
    ctx.data_mut(|d| {
        if d.get_temp::<KeyboardMenuState>(kb_id)
            .is_some_and(|kb| kb.owner_id == Some(owner_id))
        {
            d.remove::<KeyboardMenuState>(kb_id);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree_list::test_support::{find_text_center, key_input};

    #[test]
    fn keyboard_nav_handles_tab_home_end_arrows_hover_disabled_and_all_disabled() {
        let ctx = egui::Context::default();
        let owner_id = Id::new("test_menu_owner");
        let mut activated: Vec<&'static str> = Vec::new();

        let run = |activated: &mut Vec<&'static str>,
                   input: egui::RawInput,
                   open_at: Option<Pos2>,
                   all_disabled: bool| {
            let mut outcome = ContextMenuOutcome::Closed;
            let full = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let (_, resp) =
                        ui.allocate_exact_size(egui::vec2(200.0, 24.0), egui::Sense::click());
                    let resp = ui.interact(resp.rect, owner_id, egui::Sense::click());
                    outcome = show_context_menu(ui, &resp, open_at, |menu| {
                        if menu.add_button(!all_disabled, Button::new("First"), None, None) {
                            activated.push("First");
                        }
                        if menu.add_button(false, Button::new("Disabled"), None, None) {
                            activated.push("Disabled");
                        }
                        if menu.add_button(!all_disabled, Button::new("Middle"), None, None) {
                            activated.push("Middle");
                        }
                        if menu.add_button(!all_disabled, Button::new("Last"), None, None) {
                            activated.push("Last");
                        }
                    });
                });
            });
            (full, outcome)
        };

        // Open menu via keyboard anchor: focused on First (0).
        let (_, out) = run(
            &mut activated,
            egui::RawInput::default(),
            Some(Pos2::new(20.0, 20.0)),
            false,
        );
        assert!(out.is_open());

        // Tab -> Middle (1), Shift+Tab -> First (0), End -> Last (2), Home -> First (0),
        // ArrowLeft/ArrowRight are no-ops, Tab -> Middle (1), Enter activates Middle.
        for inp in [
            key_input(Key::Tab, Modifiers::NONE),
            key_input(Key::Tab, Modifiers::SHIFT),
            key_input(Key::End, Modifiers::NONE),
            key_input(Key::Home, Modifiers::NONE),
            key_input(Key::ArrowLeft, Modifiers::NONE),
            key_input(Key::ArrowRight, Modifiers::NONE),
            key_input(Key::Tab, Modifiers::NONE),
        ] {
            let (_, o) = run(&mut activated, inp, None, false);
            assert!(o.is_open());
        }
        let (_, o) = run(
            &mut activated,
            key_input(Key::Enter, Modifiers::NONE),
            None,
            false,
        );
        assert!(o.dismissed_by_keyboard());
        assert_eq!(activated, vec!["Middle"]);

        // Hovering a disabled item clears keyboard focus so Enter does not activate a stale item.
        let (open_out, o) = run(
            &mut activated,
            egui::RawInput::default(),
            Some(Pos2::new(20.0, 20.0)),
            false,
        );
        assert!(o.is_open());
        let disabled_pos = find_text_center(&open_out.shapes, &|t| t == "Disabled").unwrap();
        let _ = run(
            &mut activated,
            egui::RawInput {
                events: vec![egui::Event::PointerMoved(Pos2::new(0.0, 0.0))],
                ..Default::default()
            },
            None,
            false,
        );
        let _ = run(
            &mut activated,
            egui::RawInput {
                events: vec![egui::Event::PointerMoved(disabled_pos)],
                ..Default::default()
            },
            None,
            false,
        );
        let (_, o) = run(
            &mut activated,
            key_input(Key::Enter, Modifiers::NONE),
            None,
            false,
        );
        assert!(
            o.is_open(),
            "Enter after hovering a disabled item must not activate the previously focused item"
        );
        assert_eq!(activated, vec!["Middle"]);
        close_any(&ctx);
        assert!(!is_open_for(&ctx, owner_id));

        // All-disabled menu handles ArrowDown/Enter safely and consumes Space/Enter without panic.
        let (_, o) = run(
            &mut activated,
            egui::RawInput::default(),
            Some(Pos2::new(20.0, 20.0)),
            true,
        );
        assert!(o.is_open());
        let (_, o) = run(
            &mut activated,
            key_input(Key::ArrowDown, Modifiers::NONE),
            None,
            true,
        );
        assert!(o.is_open());
        let (_, o) = run(
            &mut activated,
            key_input(Key::Enter, Modifiers::NONE),
            None,
            true,
        );
        assert!(o.is_open());
        assert!(!ctx.input(|i| i.key_pressed(Key::Enter)));
        let (_, o) = run(
            &mut activated,
            key_input(Key::F10, Modifiers::NONE),
            None,
            true,
        );
        assert!(o.dismissed_by_keyboard());
    }

    #[test]
    fn pending_keyboard_menu_retries_at_most_once_before_clearing() {
        let ctx = egui::Context::default();
        let mut pending = PendingKeyboardMenu::default();
        pending.request(42);
        assert_eq!(pending.row_idx(), Some(42));
        assert!(!pending.take_if_matches(0));

        // First miss consumes the single retry budget; second miss clears without looping.
        pending.finish_frame(&ctx);
        assert_eq!(pending.row_idx(), Some(42));
        pending.finish_frame(&ctx);
        assert_eq!(pending.row_idx(), None);
    }

    #[test]
    fn row_menu_anchor_does_not_panic_on_inverted_or_empty_clip_rect() {
        let ctx = egui::Context::default();
        let row_rect = egui::Rect::from_min_max(Pos2::new(10.0, 40.0), Pos2::new(200.0, 64.0));
        let mut anchors = Vec::new();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                for clip in [
                    egui::Rect::NOTHING,
                    egui::Rect::from_min_max(Pos2::new(0.0, 100.0), Pos2::new(200.0, 20.0)),
                ] {
                    ui.set_clip_rect(clip);
                    anchors.push(row_menu_anchor(ui, row_rect, 12.0));
                }
                ui.set_clip_rect(egui::Rect::from_min_max(
                    Pos2::new(0.0, 0.0),
                    Pos2::new(200.0, 50.0),
                ));
                anchors.push(row_menu_anchor(ui, row_rect, 12.0));
            });
        });
        assert_eq!(anchors[0], Pos2::new(22.0, row_rect.max.y));
        assert_eq!(anchors[1], Pos2::new(22.0, row_rect.max.y));
        assert_eq!(anchors[2], Pos2::new(22.0, 50.0));
    }

    #[test]
    fn close_if_owner_clears_stale_focus_and_kb_state_without_disturbing_new_owner() {
        let ctx = egui::Context::default();
        let stale_id = Id::new("stale_menu_owner");
        let other_id = Id::new("other_menu_owner");
        let kb_owner = |ctx: &egui::Context| {
            let kb_id = kb_state_id(ctx);
            ctx.data(|d| {
                d.get_temp::<KeyboardMenuState>(kb_id)
                    .and_then(|kb| kb.owner_id)
            })
        };

        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            let kb_id = kb_state_id(ctx);
            // `bar_state` was already cleared externally, but `stale_id` still holds focus
            // and keyboard menu state.
            ctx.data_mut(|d| {
                d.insert_temp(
                    kb_id,
                    KeyboardMenuState {
                        owner_id: Some(stale_id),
                        focused_index: Some(0),
                        enabled_count: 2,
                    },
                );
            });
            ctx.memory_mut(|m| m.request_focus(stale_id));
            assert!(!is_open_for(ctx, stale_id));

            close_if_owner(ctx, stale_id);
            assert_eq!(kb_owner(ctx), None);
            assert_eq!(ctx.memory(|m| m.focused()), None);

            // When `other_id` now owns the open menu, keyboard state, and focus, closing
            // `stale_id` leaves `other_id` untouched.
            let bar_id = bar_state_id(ctx);
            let mut bar_state = menu::BarState::load(ctx, bar_id);
            menu::MenuRoot::handle_menu_response(
                &mut bar_state,
                menu::MenuResponse::Create(Pos2::new(10.0, 10.0), other_id),
            );
            bar_state.store(ctx, bar_id);
            ctx.data_mut(|d| {
                d.insert_temp(
                    kb_id,
                    KeyboardMenuState {
                        owner_id: Some(other_id),
                        focused_index: Some(1),
                        enabled_count: 3,
                    },
                );
            });
            ctx.memory_mut(|m| m.request_focus(other_id));

            close_if_owner(ctx, stale_id);
            assert!(is_open_for(ctx, other_id));
            assert_eq!(kb_owner(ctx), Some(other_id));
            assert_eq!(ctx.memory(|m| m.focused()), Some(other_id));
        });
    }
}
