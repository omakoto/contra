use eframe::egui::{self, Ui};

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
    rect: egui::Rect,
    control: TitlebarControl,
    is_focused: bool,
    show_tooltip: bool,
) -> egui::Response {
    let (id_salt, tooltip) = match control {
        TitlebarControl::Minimize => ("custom_title_bar_min", "Minimize"),
        TitlebarControl::Maximize { maximized: true } => ("custom_title_bar_max", "Restore (Alt+X)"),
        TitlebarControl::Maximize { maximized: false } => {
            ("custom_title_bar_max", "Maximize (Alt+X)")
        }
        TitlebarControl::Close => ("custom_title_bar_close", "Close (Ctrl+Q)"),
    };
    let mut resp = ui.interact(rect, egui::Id::new(id_salt), egui::Sense::click());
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

