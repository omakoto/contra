use eframe::egui::{self, Align, Layout, RichText, TopBottomPanel, Ui};

use crate::context_menu::{
    is_open_for, lock_focus_if_open, show_context_menu, ContextMenuOutcome, ContextMenuUi,
};

pub(super) const WINDOW_RESIZE_EDGE_MARGIN: f32 = 4.0;
const WINDOW_RESIZE_CORNER_MARGIN: f32 = 10.0;
/// Top/left/right inset applied to unmaximized titlebar controls so the outer 3pt
/// edge stays available for North/West/East/NorthWest/NorthEast resizing while
/// `controls_rects` still protects the 3..4pt overlap against accidental
/// `BeginResize` hits.
pub(super) const TITLEBAR_RESIZE_INSET: f32 = 3.0;
pub(super) const TITLEBAR_ICON_BUTTON_WIDTH: f32 = 28.0;
pub(super) const TITLEBAR_BUTTON_WIDTH: f32 = 34.0;
pub(super) const TITLEBAR_MIN_HEIGHT: f32 = 28.0;

#[derive(Clone, Copy)]
pub(super) enum TitlebarControl {
    Minimize,
    Maximize { maximized: bool },
    Close,
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct WindowDisplayState {
    pub(super) is_fullscreen: bool,
    pub(super) is_maximized: bool,
}

impl WindowDisplayState {
    pub(super) fn is_fullscreen(&self, ctx: &egui::Context) -> bool {
        ctx.input(|i| i.viewport().fullscreen)
            .unwrap_or(self.is_fullscreen)
    }

    pub(super) fn is_maximized(&self, ctx: &egui::Context) -> bool {
        ctx.input(|i| i.viewport().maximized)
            .unwrap_or(self.is_maximized)
    }

    pub(super) fn toggle_fullscreen(&mut self, ctx: &egui::Context) {
        self.is_fullscreen = !self.is_fullscreen(ctx);
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(self.is_fullscreen));
    }

    pub(super) fn restore(&mut self, ctx: &egui::Context) {
        if self.is_fullscreen(ctx) {
            self.is_fullscreen = false;
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
        }
        if self.is_maximized(ctx) {
            self.is_maximized = false;
            ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(false));
        }
    }

    pub(super) fn maximize(&mut self, ctx: &egui::Context) {
        if self.is_fullscreen(ctx) {
            self.is_fullscreen = false;
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
        }
        self.is_maximized = true;
        ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(true));
    }

    pub(super) fn toggle_maximize(&mut self, ctx: &egui::Context) {
        if self.is_fullscreen(ctx) {
            self.maximize(ctx);
        } else {
            self.is_maximized = !self.is_maximized(ctx);
            ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(self.is_maximized));
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TitlebarAction {
    Restore,
    Minimize,
    Maximize,
    ToggleMaximize,
    ToggleFullscreen,
    OpenSettings,
    Close,
    StartDrag,
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct TitlebarControlRects {
    pub left: Option<egui::Rect>,
    pub right: Option<egui::Rect>,
}

impl TitlebarControlRects {
    pub(super) fn contains(&self, pos: egui::Pos2) -> bool {
        self.left.is_some_and(|r| r.contains(pos)) || self.right.is_some_and(|r| r.contains(pos))
    }
}

pub(super) fn titlebar_height(ctx: &egui::Context) -> f32 {
    (ctx.style().spacing.interact_size.y + 6.0).max(TITLEBAR_MIN_HEIGHT)
}

fn compute_titlebar_control_rects_in(full_rect: egui::Rect, edge_inset: f32) -> (egui::Rect, egui::Rect) {
    let controls_w = TITLEBAR_BUTTON_WIDTH * 3.0;
    let btn_rect = egui::Rect::from_min_max(
        egui::pos2(
            (full_rect.right() - edge_inset - controls_w).max(full_rect.left()),
            full_rect.top() + edge_inset,
        ),
        egui::pos2(full_rect.right() - edge_inset, full_rect.bottom() - 1.0),
    );
    let icon_left = full_rect.left() + edge_inset;
    let icon_right = (icon_left + TITLEBAR_ICON_BUTTON_WIDTH).min(btn_rect.left());
    let icon_rect = egui::Rect::from_min_max(
        egui::pos2(icon_left, full_rect.top() + edge_inset),
        egui::pos2(icon_right.max(icon_left), full_rect.bottom() - 1.0),
    );
    (icon_rect, btn_rect)
}

/// Computes the custom titlebar's icon and window-control rectangles directly
/// from `screen_rect` and a precomputed `bar_height` so callers without a
/// `Context` handle (such as viewport input hooks) can reuse the exact layout.
pub(super) fn titlebar_control_rects_with_height(
    bar_height: f32,
    screen_rect: egui::Rect,
    is_maximized: bool,
    is_fullscreen: bool,
) -> TitlebarControlRects {
    if is_fullscreen || !screen_rect.is_positive() {
        return TitlebarControlRects::default();
    }
    let edge_inset = if is_maximized {
        0.0
    } else {
        TITLEBAR_RESIZE_INSET
    };
    let full_rect = egui::Rect::from_min_size(
        screen_rect.min,
        egui::vec2(screen_rect.width(), bar_height.min(screen_rect.height())),
    );
    let (icon_rect, btn_rect) = compute_titlebar_control_rects_in(full_rect, edge_inset);
    TitlebarControlRects {
        left: Some(icon_rect),
        right: Some(btn_rect),
    }
}

/// Computes the custom titlebar's icon and window-control rectangles directly
/// from `screen_rect` so resize-border hit testing can run before panels render.
pub(super) fn titlebar_control_rects(
    ctx: &egui::Context,
    screen_rect: egui::Rect,
    is_maximized: bool,
    is_fullscreen: bool,
) -> TitlebarControlRects {
    titlebar_control_rects_with_height(titlebar_height(ctx), screen_rect, is_maximized, is_fullscreen)
}

/// Returns a bitmask of currently pressed non-primary pointer buttons so
/// pre-pass border-resize interception ignores stale primary-down state left
/// behind when a compositor drops the release event of a prior window drag.
pub(super) fn non_primary_buttons_mask(pointer: &egui::PointerState) -> u8 {
    let mut mask = 0u8;
    for button in [
        egui::PointerButton::Secondary,
        egui::PointerButton::Middle,
        egui::PointerButton::Extra1,
        egui::PointerButton::Extra2,
    ] {
        if pointer.button_down(button) {
            mask |= 1u8 << (button as u8);
        }
    }
    mask
}

/// Intercepts a primary press on the outer resize border before `egui`'s
/// `begin_pass` runs so titlebar controls within `interact_radius` never record
/// `potential_click_id`, `click_id`, or `drag_started`.
#[allow(clippy::too_many_arguments)]
pub(super) fn intercept_border_resize_raw_input(
    bar_height: f32,
    raw_input: &mut egui::RawInput,
    fallback_screen_rect: egui::Rect,
    initial_non_primary_mask: u8,
    is_maximized: bool,
    is_fullscreen: bool,
    alt_drag_enabled: bool,
    mut over_popup: impl FnMut(egui::Pos2) -> bool,
) -> Option<egui::viewport::ResizeDirection> {
    if is_maximized || is_fullscreen {
        return None;
    }
    let screen_rect = raw_input.screen_rect.unwrap_or(fallback_screen_rect);
    if !screen_rect.is_positive() {
        return None;
    }
    let controls_rects =
        titlebar_control_rects_with_height(bar_height, screen_rect, is_maximized, is_fullscreen);
    let mut non_primary_mask = initial_non_primary_mask;
    let mut matched = None;
    for (idx, ev) in raw_input.events.iter().enumerate() {
        if let egui::Event::PointerButton {
            pos,
            button,
            pressed,
            modifiers,
        } = ev
        {
            if *button != egui::PointerButton::Primary {
                let bit = 1u8 << (*button as u8);
                if *pressed {
                    non_primary_mask |= bit;
                } else {
                    non_primary_mask &= !bit;
                }
                continue;
            }
            if alt_drag_enabled && (modifiers.alt || raw_input.modifiers.alt) {
                continue;
            }
            if *pressed
                && non_primary_mask == 0
                && !controls_rects.contains(*pos)
                && !over_popup(*pos)
            {
                if let Some(dir) = window_resize_direction(screen_rect, *pos) {
                    matched = Some((idx, dir));
                    break;
                }
            }
        }
    }
    let (match_idx, dir) = matched?;
    // Preserve earlier `Primary` events in the same coalesced frame so prior
    // releases/clicks finish cleanly in `begin_pass` before the border resize.
    let mut idx = 0usize;
    raw_input.events.retain(|ev| {
        let keep = idx < match_idx
            || !matches!(
                ev,
                egui::Event::PointerButton {
                    button: egui::PointerButton::Primary,
                    ..
                }
            );
        idx += 1;
        keep
    });
    Some(dir)
}

pub(super) fn system_menu_owner_id(scope_id: egui::Id) -> egui::Id {
    scope_id.with("drag")
}

pub(super) fn is_system_menu_open(ctx: &egui::Context, scope_id: egui::Id) -> bool {
    is_open_for(ctx, system_menu_owner_id(scope_id))
}

/// Consumes `Alt+Space` for a custom titlebar viewport, closing the system menu
/// if already open or returning `true` to open it on this frame.
pub(super) fn handle_system_menu_shortcut(ctx: &egui::Context, scope_id: egui::Id) -> bool {
    if ctx
        .input_mut(|i| {
            crate::consume_exact_binding(i, &[(egui::Modifiers::ALT, egui::Key::Space, ())])
        })
        .is_none()
    {
        return false;
    }
    if is_system_menu_open(ctx, scope_id) {
        crate::context_menu::close_any(ctx);
        false
    } else {
        true
    }
}

pub(super) struct CustomTitlebarConfig<'a> {
    pub scope_id: egui::Id,
    pub title: &'a str,
    pub is_fullscreen: bool,
    pub is_maximized: bool,
    pub hide_text: bool,
    pub open_system_menu: bool,
    pub resize_started: bool,
    pub allow_settings: bool,
    pub close_tooltip: &'a str,
    pub close_menu_label: &'a str,
    pub close_menu_shortcut: Option<&'a str>,
}

pub(super) struct CustomTitlebarOutcome {
    pub controls_rects: TitlebarControlRects,
    pub action: Option<TitlebarAction>,
}

pub(super) fn window_resize_direction(
    rect: egui::Rect,
    pos: egui::Pos2,
) -> Option<egui::viewport::ResizeDirection> {
    use egui::viewport::ResizeDirection;

    if !rect.contains(pos)
        || rect.width() <= 2.0 * WINDOW_RESIZE_EDGE_MARGIN
        || rect.height() <= 2.0 * WINDOW_RESIZE_EDGE_MARGIN
    {
        return None;
    }
    let near_left = pos.x - rect.left() <= WINDOW_RESIZE_EDGE_MARGIN;
    let near_right = rect.right() - pos.x <= WINDOW_RESIZE_EDGE_MARGIN;
    let near_top = pos.y - rect.top() <= WINDOW_RESIZE_EDGE_MARGIN;
    let near_bottom = rect.bottom() - pos.y <= WINDOW_RESIZE_EDGE_MARGIN;
    if !(near_left || near_right || near_top || near_bottom) {
        return None;
    }

    let left = near_left || ((near_top || near_bottom) && pos.x - rect.left() <= WINDOW_RESIZE_CORNER_MARGIN);
    let right =
        near_right || ((near_top || near_bottom) && rect.right() - pos.x <= WINDOW_RESIZE_CORNER_MARGIN);
    let top = near_top || ((near_left || near_right) && pos.y - rect.top() <= WINDOW_RESIZE_CORNER_MARGIN);
    let bottom = near_bottom
        || ((near_left || near_right) && rect.bottom() - pos.y <= WINDOW_RESIZE_CORNER_MARGIN);

    match (left, right, top, bottom) {
        (true, false, true, false) => Some(ResizeDirection::NorthWest),
        (false, true, true, false) => Some(ResizeDirection::NorthEast),
        (true, false, false, true) => Some(ResizeDirection::SouthWest),
        (false, true, false, true) => Some(ResizeDirection::SouthEast),
        (true, false, false, false) => Some(ResizeDirection::West),
        (false, true, false, false) => Some(ResizeDirection::East),
        (false, false, true, false) => Some(ResizeDirection::North),
        (false, false, false, true) => Some(ResizeDirection::South),
        _ => None,
    }
}

#[derive(Clone, Copy)]
enum GridThird {
    Low,
    Mid,
    High,
}

fn classify_grid_third(rel: f64) -> GridThird {
    if rel < 1.0 / 3.0 {
        GridThird::Low
    } else if rel > 2.0 / 3.0 {
        GridThird::High
    } else {
        GridThird::Mid
    }
}

pub(super) fn alt_drag_resize_direction(
    rect: egui::Rect,
    pos: egui::Pos2,
) -> egui::viewport::ResizeDirection {
    use egui::viewport::ResizeDirection;

    let width = rect.width() as f64;
    let height = rect.height() as f64;
    if !width.is_finite()
        || !height.is_finite()
        || width <= 0.0
        || height <= 0.0
        || !pos.x.is_finite()
        || !pos.y.is_finite()
    {
        return ResizeDirection::SouthEast;
    }

    let rel_x = (pos.x as f64 - rect.left() as f64) / width;
    let rel_y = (pos.y as f64 - rect.top() as f64) / height;

    match (classify_grid_third(rel_y), classify_grid_third(rel_x)) {
        (GridThird::Low, GridThird::Low) => ResizeDirection::NorthWest,
        (GridThird::Low, GridThird::Mid) => ResizeDirection::North,
        (GridThird::Low, GridThird::High) => ResizeDirection::NorthEast,
        (GridThird::Mid, GridThird::Low) => ResizeDirection::West,
        (GridThird::Mid, GridThird::High) => ResizeDirection::East,
        (GridThird::High, GridThird::Low) => ResizeDirection::SouthWest,
        (GridThird::High, GridThird::Mid) => ResizeDirection::South,
        (GridThird::High, GridThird::High) => ResizeDirection::SouthEast,
        // Center cell falls back to the nearest corner so Alt+Right-drag works
        // everywhere inside the window without requiring precise edge targeting.
        (GridThird::Mid, GridThird::Mid) => match (rel_x < 0.5, rel_y < 0.5) {
            (true, true) => ResizeDirection::NorthWest,
            (false, true) => ResizeDirection::NorthEast,
            (true, false) => ResizeDirection::SouthWest,
            (false, false) => ResizeDirection::SouthEast,
        },
    }
}

pub(super) fn resize_cursor_icon(dir: egui::viewport::ResizeDirection) -> egui::CursorIcon {
    use egui::viewport::ResizeDirection;

    match dir {
        ResizeDirection::North | ResizeDirection::South => egui::CursorIcon::ResizeVertical,
        ResizeDirection::East | ResizeDirection::West => egui::CursorIcon::ResizeHorizontal,
        ResizeDirection::NorthWest | ResizeDirection::SouthEast => egui::CursorIcon::ResizeNwSe,
        ResizeDirection::NorthEast | ResizeDirection::SouthWest => egui::CursorIcon::ResizeNeSw,
    }
}

pub(super) fn paint_titlebar_control_button(
    ui: &mut Ui,
    scope_id: egui::Id,
    rect: egui::Rect,
    control: TitlebarControl,
    is_focused: bool,
    show_tooltip: bool,
    close_tooltip: &str,
) -> egui::Response {
    let (id_salt, tooltip) = match control {
        TitlebarControl::Minimize => ("min", "Minimize"),
        TitlebarControl::Maximize { maximized: true } => ("max", "Restore (Alt+X)"),
        TitlebarControl::Maximize { maximized: false } => ("max", "Maximize (Alt+X)"),
        TitlebarControl::Close => ("close", close_tooltip),
    };
    let mut resp = ui.interact(rect, scope_id.with(id_salt), egui::Sense::click());
    if show_tooltip {
        resp = resp.on_hover_text(tooltip);
    }

    let visuals = ui.visuals();
    let is_close = matches!(control, TitlebarControl::Close);
    let bg = if resp.is_pointer_button_down_on() {
        if is_close {
            egui::Color32::from_rgb(190, 44, 44)
        } else {
            visuals.widgets.active.weak_bg_fill
        }
    } else if resp.hovered() {
        if is_close {
            egui::Color32::from_rgb(220, 62, 62)
        } else {
            visuals.widgets.hovered.weak_bg_fill
        }
    } else {
        egui::Color32::TRANSPARENT
    };
    if bg != egui::Color32::TRANSPARENT {
        ui.painter().rect_filled(rect, 0.0, bg);
    }

    let icon_color = if is_close && (resp.hovered() || resp.is_pointer_button_down_on()) {
        egui::Color32::WHITE
    } else if is_focused || resp.hovered() {
        visuals.strong_text_color()
    } else {
        visuals.weak_text_color()
    };
    let stroke = egui::Stroke::new(1.25_f32, icon_color);
    let c = rect.center();
    let painter = ui.painter();

    match control {
        TitlebarControl::Minimize => {
            painter.line_segment(
                [egui::pos2(c.x - 4.5, c.y + 1.0), egui::pos2(c.x + 4.5, c.y + 1.0)],
                stroke,
            );
        }
        TitlebarControl::Maximize { maximized: false } => {
            painter.rect_stroke(
                egui::Rect::from_center_size(c, egui::vec2(9.0, 9.0)),
                0.0,
                stroke,
                egui::StrokeKind::Middle,
            );
        }
        TitlebarControl::Maximize { maximized: true } => {
            let front = egui::Rect::from_center_size(
                egui::pos2(c.x - 1.0, c.y + 1.0),
                egui::vec2(7.0, 7.0),
            );
            painter.rect_stroke(front, 0.0, stroke, egui::StrokeKind::Middle);
            let back = front.translate(egui::vec2(2.0, -2.0));
            painter.line_segment([egui::pos2(back.left(), back.top()), back.right_top()], stroke);
            painter.line_segment(
                [back.right_top(), egui::pos2(back.right(), back.bottom())],
                stroke,
            );
        }
        TitlebarControl::Close => {
            let r = 4.0;
            painter.line_segment(
                [egui::pos2(c.x - r, c.y - r), egui::pos2(c.x + r, c.y + r)],
                stroke,
            );
            painter.line_segment(
                [egui::pos2(c.x - r, c.y + r), egui::pos2(c.x + r, c.y - r)],
                stroke,
            );
        }
    }
    resp
}

fn show_system_menu_items(
    menu: &mut ContextMenuUi<'_>,
    cfg: &CustomTitlebarConfig<'_>,
    action: &mut Option<TitlebarAction>,
) {
    let can_restore = cfg.is_maximized || cfg.is_fullscreen;
    let can_maximize = !cfg.is_maximized || cfg.is_fullscreen;

    let mut restore_btn = egui::Button::new("Restore");
    if cfg.is_maximized && !cfg.is_fullscreen {
        restore_btn = restore_btn.shortcut_text("Alt+X");
    }
    if menu.add_button(can_restore, restore_btn, None, None) {
        *action = Some(TitlebarAction::Restore);
    }

    if menu.button("Minimize") {
        *action = Some(TitlebarAction::Minimize);
    }

    let mut maximize_btn = egui::Button::new("Maximize");
    if can_maximize {
        maximize_btn = maximize_btn.shortcut_text("Alt+X");
    }
    if menu.add_button(can_maximize, maximize_btn, None, None) {
        *action = Some(TitlebarAction::Maximize);
    }

    let fullscreen_label = if cfg.is_fullscreen {
        "Exit fullscreen"
    } else {
        "Fullscreen"
    };
    if menu.add_button(
        true,
        egui::Button::new(fullscreen_label).shortcut_text("F11"),
        None,
        None,
    ) {
        *action = Some(TitlebarAction::ToggleFullscreen);
    }

    menu.separator();

    if menu.add_button(
        cfg.allow_settings,
        egui::Button::new("Settings").shortcut_text(super::SETTINGS_SHORTCUT_LABEL),
        None,
        None,
    ) {
        *action = Some(TitlebarAction::OpenSettings);
    }

    menu.separator();

    let mut close_btn = egui::Button::new(cfg.close_menu_label);
    if let Some(shortcut) = cfg.close_menu_shortcut {
        close_btn = close_btn.shortcut_text(shortcut);
    }
    if menu.add_button(true, close_btn, None, None) {
        *action = Some(TitlebarAction::Close);
    }
}

fn finish_system_menu_outcome(ctx: &egui::Context, outcome: ContextMenuOutcome) {
    if let ContextMenuOutcome::JustClosed { id, .. } = outcome {
        if ctx.memory(|m| m.has_focus(id)) {
            ctx.memory_mut(|m| m.surrender_focus(id));
        }
        ctx.request_repaint();
    }
}

fn show_fullscreen_system_menu(
    ctx: &egui::Context,
    menu_id: egui::Id,
    cfg: &CustomTitlebarConfig<'_>,
) -> Option<TitlebarAction> {
    let mut action = None;
    lock_focus_if_open(ctx, Some(menu_id));
    let anchor_rect = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::Vec2::ZERO);
    let ui = egui::Ui::new(
        ctx.clone(),
        cfg.scope_id.with("fs_menu_anchor"),
        egui::UiBuilder::new()
            .layer_id(egui::LayerId::background())
            .max_rect(anchor_rect),
    );
    let anchor_resp = ui.interact(anchor_rect, menu_id, egui::Sense::hover());
    let open_at = cfg.open_system_menu.then_some(egui::pos2(4.0, 4.0));
    let outcome = show_context_menu(&ui, &anchor_resp, open_at, |menu| {
        show_system_menu_items(menu, cfg, &mut action);
    });
    finish_system_menu_outcome(ctx, outcome);
    action
}

/// Renders an in-app titlebar when native/winit window decorations are disabled
/// (e.g., on WSLg Wayland to avoid Weston 9's `wl_shm_pool.resize` crash).
/// Returns the bounding rectangles of the titlebar control buttons (so resize
/// edge detection does not steal clicks from them) and any triggered window action.
pub(super) fn show_custom_title_bar(
    ctx: &egui::Context,
    cfg: CustomTitlebarConfig<'_>,
) -> CustomTitlebarOutcome {
    let menu_id = system_menu_owner_id(cfg.scope_id);
    let menu_was_open = is_open_for(ctx, menu_id);

    if cfg.is_fullscreen {
        let action = if !cfg.hide_text && (cfg.open_system_menu || menu_was_open) {
            show_fullscreen_system_menu(ctx, menu_id, &cfg)
        } else {
            None
        };
        return CustomTitlebarOutcome {
            controls_rects: TitlebarControlRects::default(),
            action,
        };
    }

    let icon_id = cfg.scope_id.with("icon");
    // Keep keyboard focus locked on the menu while it is open unless the app
    // icon itself currently holds focus (so Enter/Space on the icon can toggle
    // the menu closed without activating a menu item).
    if !(menu_was_open && ctx.memory(|m| m.has_focus(icon_id))) {
        lock_focus_if_open(ctx, Some(menu_id));
    }

    let is_focused = ctx.input(|i| i.viewport().focused).unwrap_or(true);
    let bar_height = titlebar_height(ctx);
    let edge_inset = if cfg.is_maximized {
        0.0
    } else {
        TITLEBAR_RESIZE_INSET
    };

    let visuals = ctx.style().visuals.clone();
    let bar_fill = visuals.panel_fill;
    let sep_color = visuals.widgets.noninteractive.bg_stroke.color;
    let title_color = if is_focused {
        visuals.strong_text_color()
    } else {
        visuals.weak_text_color()
    };

    let mut action = None;
    let mut controls_rects = TitlebarControlRects::default();

    TopBottomPanel::top(cfg.scope_id)
        .exact_height(bar_height)
        .frame(
            egui::Frame::NONE
                .fill(bar_fill)
                .stroke(egui::Stroke::NONE),
        )
        .show_separator_line(false)
        .show(ctx, |ui| {
            let full_rect = ui.max_rect();
            ui.painter().hline(
                full_rect.x_range(),
                full_rect.bottom() - 0.5,
                egui::Stroke::new(1.0_f32, sep_color),
            );

            let (icon_rect, btn_rect) = compute_titlebar_control_rects_in(full_rect, edge_inset);
            controls_rects.right = Some(btn_rect);
            controls_rects.left = Some(icon_rect);

            let icon_resp = ui.interact(icon_rect, icon_id, egui::Sense::click());
            let icon_bg = if menu_was_open || icon_resp.is_pointer_button_down_on() {
                visuals.widgets.active.weak_bg_fill
            } else if icon_resp.hovered() {
                visuals.widgets.hovered.weak_bg_fill
            } else {
                egui::Color32::TRANSPARENT
            };
            if icon_bg != egui::Color32::TRANSPARENT {
                ui.painter().rect_filled(icon_rect, 0.0, icon_bg);
            }
            let icon_img_rect =
                egui::Rect::from_center_size(icon_rect.center(), egui::vec2(16.0, 16.0));
            ui.scope_builder(egui::UiBuilder::new().max_rect(icon_img_rect), |ui| {
                let _ = crate::icon::show_app_icon(ui, 16.0);
            });
            if !cfg.hide_text && !menu_was_open {
                icon_resp.clone().on_hover_text("Window menu");
            }

            // Leave the outer resize margin free on unmaximized windows so dragging
            // the top border starts a compositor resize instead of a window move.
            let drag_min_x = icon_rect.right().max(
                full_rect.left()
                    + if cfg.is_maximized {
                        0.0
                    } else {
                        WINDOW_RESIZE_EDGE_MARGIN
                    },
            );
            let drag_min_y = full_rect.top()
                + if cfg.is_maximized {
                    0.0
                } else {
                    WINDOW_RESIZE_EDGE_MARGIN
                };
            let drag_rect = egui::Rect::from_min_max(
                egui::pos2(drag_min_x, drag_min_y),
                egui::pos2(btn_rect.left().max(drag_min_x), full_rect.bottom() - 1.0),
            );
            let drag_resp = ui.interact(drag_rect, menu_id, egui::Sense::click_and_drag());
            if drag_resp.double_clicked_by(egui::PointerButton::Primary) {
                action = Some(TitlebarAction::ToggleMaximize);
            } else if drag_resp.drag_started_by(egui::PointerButton::Primary) {
                action = Some(TitlebarAction::StartDrag);
            }

            // Paint ellipsized window title to the right of the app icon button.
            let title_left = icon_rect.right() + 4.0;
            let title_area = egui::Rect::from_min_max(
                egui::pos2(title_left, full_rect.top()),
                egui::pos2(
                    (btn_rect.left() - 6.0).max(title_left),
                    full_rect.bottom() - 1.0,
                ),
            );
            ui.scope_builder(egui::UiBuilder::new().max_rect(title_area), |ui| {
                ui.set_clip_rect(title_area.intersect(ui.clip_rect()));
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    if !cfg.hide_text {
                        ui.add(
                            egui::Label::new(RichText::new(cfg.title).color(title_color))
                                .truncate()
                                .selectable(false),
                        );
                    }
                });
            });

            if !cfg.hide_text {
                let icon_anchor = egui::pos2(icon_rect.left(), full_rect.bottom());
                let icon_primary_pressed = !cfg.resize_started
                    && icon_resp.is_pointer_button_down_on()
                    && ui.input(|i| i.pointer.primary_pressed());
                let icon_kb_click = icon_resp.clicked()
                    && !icon_resp.clicked_by(egui::PointerButton::Primary)
                    && ui.input(|i| i.modifiers.is_none());
                if icon_kb_click {
                    const ACTIVATE: &[(egui::Modifiers, egui::Key, ())] = &[
                        (egui::Modifiers::NONE, egui::Key::Enter, ()),
                        (egui::Modifiers::NONE, egui::Key::Space, ()),
                    ];
                    let _ = ui.input_mut(|i| crate::consume_exact_binding(i, ACTIVATE));
                }
                // Open on primary press (rather than release) when closed so a subsequent
                // press on the icon while the menu is open dismisses cleanly without
                // reopening on release. Keep `icon_resp` out of `show_context_menu`'s owner
                // so holding the mouse button across a repaint frame does not satisfy
                // `hovered && primary_down` and close the menu before mouse-up.
                let open_at = if !menu_was_open
                    && (cfg.open_system_menu || icon_primary_pressed || icon_kb_click)
                {
                    Some(icon_anchor)
                } else if !menu_was_open && icon_resp.secondary_clicked() {
                    Some(
                        ui.input(|i| i.pointer.interact_pos())
                            .unwrap_or(icon_anchor),
                    )
                } else {
                    None
                };
                if menu_was_open && icon_kb_click {
                    crate::context_menu::close_any(ctx);
                }
                let outcome = show_context_menu(ui, &drag_resp, open_at, |menu| {
                    show_system_menu_items(menu, &cfg, &mut action);
                });
                finish_system_menu_outcome(ctx, outcome);
            }

            // Paint Minimize, Maximize/Restore, and Close controls on the right.
            let btn_h = btn_rect.height().max(1.0);
            let min_rect = egui::Rect::from_min_size(
                btn_rect.min,
                egui::vec2(TITLEBAR_BUTTON_WIDTH, btn_h),
            );
            let max_rect = egui::Rect::from_min_size(
                egui::pos2(min_rect.right(), btn_rect.top()),
                egui::vec2(TITLEBAR_BUTTON_WIDTH, btn_h),
            );
            let close_rect = egui::Rect::from_min_size(
                egui::pos2(max_rect.right(), btn_rect.top()),
                egui::vec2(TITLEBAR_BUTTON_WIDTH, btn_h),
            );
            let clicked_outside_resize = |resp: &egui::Response| -> bool {
                resp.clicked()
                    && !(cfg.resize_started && resp.clicked_by(egui::PointerButton::Primary))
            };
            if clicked_outside_resize(&paint_titlebar_control_button(
                ui,
                cfg.scope_id,
                min_rect,
                TitlebarControl::Minimize,
                is_focused,
                !cfg.hide_text,
                cfg.close_tooltip,
            )) {
                action = Some(TitlebarAction::Minimize);
            }
            if clicked_outside_resize(&paint_titlebar_control_button(
                ui,
                cfg.scope_id,
                max_rect,
                TitlebarControl::Maximize {
                    maximized: cfg.is_maximized,
                },
                is_focused,
                !cfg.hide_text,
                cfg.close_tooltip,
            )) {
                action = Some(TitlebarAction::ToggleMaximize);
            }
            if clicked_outside_resize(&paint_titlebar_control_button(
                ui,
                cfg.scope_id,
                close_rect,
                TitlebarControl::Close,
                is_focused,
                !cfg.hide_text,
                cfg.close_tooltip,
            )) {
                action = Some(TitlebarAction::Close);
            }
        });

    CustomTitlebarOutcome {
        controls_rects,
        action,
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct ResizeBorderOutcome {
    pub cursor: Option<egui::CursorIcon>,
    pub started: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct WindowShortcutOutcome {
    pub(super) open_system_menu: bool,
    pub(super) suppress_resize: bool,
}

/// Applies a border resize intercepted during raw-input preprocessing once
/// same-frame guards have passed.
pub(super) fn apply_intercepted_border_resize(
    ctx: &egui::Context,
    dir: egui::ResizeDirection,
    outcome: &mut ResizeBorderOutcome,
) {
    ctx.stop_dragging();
    ctx.send_viewport_cmd(egui::ViewportCommand::BeginResize(dir));
    let cursor = resize_cursor_icon(dir);
    ctx.set_cursor_icon(cursor);
    outcome.cursor = Some(cursor);
    outcome.started = true;
}

/// Handles outer-edge resize cursors, `ViewportCommand::BeginResize`, and a
/// subtle 1px frame outline when using the in-app borderless window chrome.
/// Call before content panels so initiating a resize suppresses the primary
/// press before downstream widgets can react to it.
pub(super) fn handle_window_resize_borders(
    ctx: &egui::Context,
    scope_id: egui::Id,
    is_maximized: bool,
    is_fullscreen: bool,
    suppress_start: bool,
    controls_rects: TitlebarControlRects,
) -> ResizeBorderOutcome {
    if is_maximized || is_fullscreen {
        return ResizeBorderOutcome::default();
    }

    let screen_rect = ctx.content_rect();
    let border_color = ctx.style().visuals.widgets.noninteractive.bg_stroke.color;
    let painter = ctx.layer_painter(egui::LayerId::new(
        egui::Order::Foreground,
        scope_id.with("window_border"),
    ));
    painter.rect_stroke(
        screen_rect,
        0.0,
        egui::Stroke::new(1.0_f32, border_color),
        egui::StrokeKind::Inside,
    );

    let (hover_pos, any_down, other_down, primary_pressed) = ctx.input(|i| {
        let other = i.pointer.button_down(egui::PointerButton::Secondary)
            || i.pointer.button_down(egui::PointerButton::Middle)
            || i.pointer.button_down(egui::PointerButton::Extra1)
            || i.pointer.button_down(egui::PointerButton::Extra2);
        (
            i.pointer.hover_pos().or_else(|| i.pointer.interact_pos()),
            i.pointer.any_down(),
            other,
            i.pointer.primary_pressed(),
        )
    });
    // Do not hijack an in-progress drag (e.g., text selection or scrollbar drag)
    // or a press while another mouse button is already held.
    if other_down || (any_down && !primary_pressed) {
        return ResizeBorderOutcome::default();
    }
    let Some(pos) = hover_pos else {
        return ResizeBorderOutcome::default();
    };
    if controls_rects.contains(pos) {
        return ResizeBorderOutcome::default();
    }
    // Do not intercept pointer hovers/clicks over floating modals or popups
    // whose edges touch the viewport border.
    if ctx
        .layer_id_at(pos)
        .is_some_and(|id| id.order > egui::Order::Background)
    {
        return ResizeBorderOutcome::default();
    }
    if let Some(dir) = window_resize_direction(screen_rect, pos) {
        let cursor = resize_cursor_icon(dir);
        ctx.set_cursor_icon(cursor);
        if primary_pressed && !suppress_start {
            ctx.send_viewport_cmd(egui::ViewportCommand::BeginResize(dir));
            // Clear the primary press and cached pointer state so panels and
            // content rendered later in this pass (and on a subsequent release)
            // do not also act on the compositor resize grab.
            ctx.input_mut(|i| {
                i.events.retain(|e| {
                    !matches!(
                        e,
                        egui::Event::PointerButton {
                            button: egui::PointerButton::Primary,
                            ..
                        }
                    )
                });
                i.pointer = egui::PointerState::default();
            });
            ctx.stop_dragging();
            return ResizeBorderOutcome {
                cursor: Some(cursor),
                started: true,
            };
        }
        return ResizeBorderOutcome {
            cursor: Some(cursor),
            started: false,
        };
    }
    ResizeBorderOutcome::default()
}

