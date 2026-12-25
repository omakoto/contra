use eframe::egui::{self, Align, Layout, RichText, TopBottomPanel, Ui};

pub(super) const WINDOW_RESIZE_EDGE_MARGIN: f32 = 4.0;
const WINDOW_RESIZE_CORNER_MARGIN: f32 = 10.0;
/// Top/right inset applied to unmaximized titlebar controls so the outer 3pt
/// edge stays available for North/East/NorthEast resizing while `controls_rect`
/// still protects the 3..4pt overlap against accidental `BeginResize` hits.
pub(super) const TITLEBAR_RESIZE_INSET: f32 = 3.0;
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

    pub(super) fn toggle_maximize(&mut self, ctx: &egui::Context) {
        if self.is_fullscreen(ctx) {
            self.is_fullscreen = false;
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
            self.is_maximized = true;
        } else {
            self.is_maximized = !self.is_maximized(ctx);
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(self.is_maximized));
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TitlebarAction {
    Minimize,
    ToggleMaximize,
    Close,
    StartDrag,
}

pub(super) struct CustomTitlebarConfig<'a> {
    pub scope_id: egui::Id,
    pub title: &'a str,
    pub is_fullscreen: bool,
    pub is_maximized: bool,
    pub hide_text: bool,
    pub close_tooltip: &'a str,
}

pub(super) struct CustomTitlebarOutcome {
    pub controls_rect: Option<egui::Rect>,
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

/// Renders an in-app titlebar when native/winit window decorations are disabled
/// (e.g., on WSLg Wayland to avoid Weston 9's `wl_shm_pool.resize` crash).
/// Returns the bounding rectangle of the window-control buttons (so resize edge
/// detection does not steal clicks from them) and any triggered window action.
pub(super) fn show_custom_title_bar(
    ctx: &egui::Context,
    cfg: CustomTitlebarConfig<'_>,
) -> CustomTitlebarOutcome {
    if cfg.is_fullscreen {
        return CustomTitlebarOutcome {
            controls_rect: None,
            action: None,
        };
    }
    let is_focused = ctx.input(|i| i.viewport().focused).unwrap_or(true);
    let bar_height = (ctx.style().spacing.interact_size.y + 6.0).max(TITLEBAR_MIN_HEIGHT);
    let top_inset = if cfg.is_maximized {
        0.0
    } else {
        TITLEBAR_RESIZE_INSET
    };
    let right_inset = if cfg.is_maximized {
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
    let mut controls_rect = None;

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

            let controls_w = TITLEBAR_BUTTON_WIDTH * 3.0;
            let btn_rect = egui::Rect::from_min_max(
                egui::pos2(
                    (full_rect.right() - right_inset - controls_w).max(full_rect.left()),
                    full_rect.top() + top_inset,
                ),
                egui::pos2(full_rect.right() - right_inset, full_rect.bottom() - 1.0),
            );
            controls_rect = Some(btn_rect);

            // Leave the outer resize margin free on unmaximized windows so dragging
            // the top/left border starts a compositor resize instead of a window move.
            let drag_min_x = full_rect.left()
                + if cfg.is_maximized {
                    0.0
                } else {
                    WINDOW_RESIZE_EDGE_MARGIN
                };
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
            let drag_resp = ui.interact(
                drag_rect,
                cfg.scope_id.with("drag"),
                egui::Sense::click_and_drag(),
            );
            if drag_resp.double_clicked_by(egui::PointerButton::Primary) {
                action = Some(TitlebarAction::ToggleMaximize);
            } else if drag_resp.drag_started_by(egui::PointerButton::Primary) {
                action = Some(TitlebarAction::StartDrag);
            }

            // Paint app icon and ellipsized window title inside the left portion of the bar.
            let title_area = egui::Rect::from_min_max(
                egui::pos2(full_rect.left() + 8.0, full_rect.top()),
                egui::pos2(
                    (btn_rect.left() - 6.0).max(full_rect.left() + 8.0),
                    full_rect.bottom() - 1.0,
                ),
            );
            ui.scope_builder(egui::UiBuilder::new().max_rect(title_area), |ui| {
                ui.set_clip_rect(title_area.intersect(ui.clip_rect()));
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    let _ = crate::icon::show_app_icon(ui, 16.0);
                    if !cfg.hide_text {
                        ui.add(
                            egui::Label::new(RichText::new(cfg.title).color(title_color))
                                .truncate()
                                .selectable(false),
                        );
                    }
                });
            });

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
            if paint_titlebar_control_button(
                ui,
                cfg.scope_id,
                min_rect,
                TitlebarControl::Minimize,
                is_focused,
                !cfg.hide_text,
                cfg.close_tooltip,
            )
            .clicked()
            {
                action = Some(TitlebarAction::Minimize);
            }
            if paint_titlebar_control_button(
                ui,
                cfg.scope_id,
                max_rect,
                TitlebarControl::Maximize {
                    maximized: cfg.is_maximized,
                },
                is_focused,
                !cfg.hide_text,
                cfg.close_tooltip,
            )
            .clicked()
            {
                action = Some(TitlebarAction::ToggleMaximize);
            }
            if paint_titlebar_control_button(
                ui,
                cfg.scope_id,
                close_rect,
                TitlebarControl::Close,
                is_focused,
                !cfg.hide_text,
                cfg.close_tooltip,
            )
            .clicked()
            {
                action = Some(TitlebarAction::Close);
            }
        });

    CustomTitlebarOutcome {
        controls_rect,
        action,
    }
}

/// Handles outer-edge resize cursors, `ViewportCommand::BeginResize`, and a
/// subtle 1px frame outline when using the in-app borderless window chrome.
/// Returns `true` when a compositor resize was initiated.
pub(super) fn handle_window_resize_borders(
    ctx: &egui::Context,
    scope_id: egui::Id,
    is_maximized: bool,
    is_fullscreen: bool,
    allow_close: bool,
    controls_rect: Option<egui::Rect>,
) -> bool {
    if is_maximized || is_fullscreen {
        return false;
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

    let (hover_pos, any_down, primary_pressed) = ctx.input(|i| {
        (
            i.pointer.hover_pos().or_else(|| i.pointer.interact_pos()),
            i.pointer.any_down(),
            i.pointer.primary_pressed(),
        )
    });
    // Do not hijack an in-progress drag (e.g., text selection or scrollbar drag)
    // that started inside the window and crossed near an edge.
    if any_down && !primary_pressed {
        return false;
    }
    let Some(pos) = hover_pos else {
        return false;
    };
    if controls_rect.is_some_and(|r| r.contains(pos)) {
        return false;
    }
    // Do not intercept pointer hovers/clicks over floating modals or popups
    // whose edges touch the viewport border.
    if ctx
        .layer_id_at(pos)
        .is_some_and(|id| id.order > egui::Order::Background)
    {
        return false;
    }
    if let Some(dir) = window_resize_direction(screen_rect, pos) {
        ctx.set_cursor_icon(resize_cursor_icon(dir));
        if primary_pressed && !allow_close {
            ctx.send_viewport_cmd(egui::ViewportCommand::BeginResize(dir));
            return true;
        }
    }
    false
}

