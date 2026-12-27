//! Shared toolbar trailing-status layout and floating status toast overlay.
//!
//! All tab views share two patterns for status feedback:
//! - Persistent counts/summaries at the trailing edge of a toolbar use
//!   [`ToolbarTrailing`], which right-aligns inline when space remains on the
//!   current row and wraps onto its own row otherwise so it never overlaps
//!   preceding toolbar controls.
//! - Transient status messages (`status_message`) render as a floating
//!   bottom-right toast via [`show_status_toast`], avoiding toolbar height
//!   jumps and overlaps while auto-dismissing without continuous animations.

use std::time::Duration;

use eframe::egui::text::{LayoutJob, TextFormat, TextWrapping};
use eframe::egui::{
    Align, Area, Color32, CornerRadius, CursorIcon, Frame, Id, Label, Layout, Margin, Order, Pos2,
    Rect, RichText, Sense, Stroke, TextStyle, TextWrapMode, Ui, WidgetText,
};
#[cfg(test)]
use eframe::egui;

use crate::theme::Palette;

/// Width reserved for `egui::Separator::default()` in a horizontal toolbar row.
const TOOLBAR_SEPARATOR_WIDTH: f32 = 6.0;

const TOAST_MARGIN_X: f32 = 18.0;
const TOAST_MARGIN_Y: f32 = 16.0;
const TOAST_MAX_WIDTH: f32 = 520.0;
const TOAST_MAX_ROWS: usize = 6;
const TOAST_ACCENT_WIDTH: f32 = 3.0;
const TOAST_CORNER_RADIUS: u8 = 6;
const TOAST_INNER_MARGIN_LEFT: i8 = 12;
const TOAST_INNER_MARGIN_RIGHT: i8 = 10;
const TOAST_INNER_MARGIN_Y: i8 = 8;

/// Default auto-dismiss duration for transient status toasts.
pub const DEFAULT_TOAST_DURATION_SECS: f64 = 5.0;
const LONG_TOAST_DURATION_SECS: f64 = 8.0;
const LONG_TOAST_CHAR_THRESHOLD: usize = 80;
const HOVER_RESUME_GRACE_SECS: f64 = 2.0;

/// Measures the single-line rendered width of `text` in `style` without wrapping.
pub fn measure_widget_text_width(
    ui: &Ui,
    text: impl Into<WidgetText>,
    style: TextStyle,
) -> f32 {
    text.into()
        .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, style)
        .size()
        .x
        .ceil()
}

/// One text segment inside [`ToolbarTrailing`].
pub struct ToolbarStatusItem<'a> {
    pub text: &'a str,
    pub color: Color32,
}

/// Trailing toolbar summary segments (in left-to-right reading order) that
/// right-align inline when room remains on the current row and wrap cleanly
/// onto a dedicated row below otherwise.
pub struct ToolbarTrailing<'a> {
    items: &'a [ToolbarStatusItem<'a>],
    style: TextStyle,
}

impl<'a> ToolbarTrailing<'a> {
    pub fn body(items: &'a [ToolbarStatusItem<'a>]) -> Self {
        Self {
            items,
            style: TextStyle::Body,
        }
    }

    pub fn small(items: &'a [ToolbarStatusItem<'a>]) -> Self {
        Self {
            items,
            style: TextStyle::Small,
        }
    }

    fn rich_text(&self, item: &ToolbarStatusItem<'_>) -> RichText {
        let text = RichText::new(item.text).color(item.color);
        if self.style == TextStyle::Small {
            text.small()
        } else {
            text
        }
    }

    pub fn total_width(&self, ui: &Ui) -> f32 {
        if self.items.is_empty() {
            return 0.0;
        }
        let spacing = ui.spacing().item_spacing.x;
        let sep_stride = spacing + TOOLBAR_SEPARATOR_WIDTH + spacing;
        let mut total = 0.0;
        for (idx, item) in self.items.iter().enumerate() {
            if idx > 0 {
                total += sep_stride;
            }
            total += measure_widget_text_width(ui, self.rich_text(item), self.style.clone());
        }
        total
    }

    fn show_rtl(&self, ui: &mut Ui) {
        for (idx, item) in self.items.iter().rev().enumerate() {
            if idx > 0 {
                ui.separator();
            }
            ui.label(self.rich_text(item));
        }
    }

    /// Renders the segments right-aligned on the current toolbar row when the
    /// remaining width is wide enough to avoid overlapping earlier controls.
    /// Returns `true` if rendered inline (or empty), or `false` when the caller
    /// must render them below via [`Self::show_wrapped_row`].
    pub fn try_show_inline(&self, ui: &mut Ui) -> bool {
        if self.items.is_empty() {
            return true;
        }
        let remaining_w = ui.available_rect_before_wrap().width().max(0.0);
        if self.total_width(ui) > remaining_w {
            return false;
        }
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            self.show_rtl(ui);
        });
        true
    }

    /// Renders the segments on their own row below wrapped toolbar controls.
    /// Right-aligns on a single row when they fit, or wraps cleanly within
    /// narrow viewports so text never overflows past either edge.
    pub fn show_wrapped_row(&self, ui: &mut Ui) {
        if self.items.is_empty() {
            return;
        }
        let row_w = ui.available_width();
        if self.total_width(ui) <= row_w {
            ui.horizontal(|ui| {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    self.show_rtl(ui);
                });
            });
        } else {
            ui.horizontal_wrapped(|ui| {
                for (idx, item) in self.items.iter().enumerate() {
                    if idx > 0 {
                        ui.separator();
                    }
                    ui.add(Label::new(self.rich_text(item)).wrap());
                }
            });
        }
    }
}

/// Per-tab auto-dismiss timer state for floating status toasts.
#[derive(Default)]
pub struct StatusToastTracker {
    shown_text: Option<String>,
    expires_at: Option<f64>,
    generation: u64,
    shown_generation: u64,
    was_hovered: bool,
}

impl StatusToastTracker {
    /// Marks the current toast as freshly triggered so repeating the exact same
    /// status message while already visible resets its auto-dismiss timer.
    pub fn bump(&mut self) {
        self.generation = self.generation.wrapping_add(1);
    }

    fn reset(&mut self) {
        self.shown_text = None;
        self.expires_at = None;
        self.was_hovered = false;
    }
}

fn toast_duration_secs(msg: &str) -> f64 {
    if msg.chars().count() > LONG_TOAST_CHAR_THRESHOLD {
        LONG_TOAST_DURATION_SECS
    } else {
        DEFAULT_TOAST_DURATION_SECS
    }
}

/// Renders `status_message` as a floating toast anchored to the bottom-right of
/// `anchor_rect`.
///
/// - Renders at `Order::Middle` inside normal `Order::Background` panels (above
///   tab content, below `Order::Foreground` context menus/popups and below later
///   `Order::Middle` modal windows), and steps up to `Order::Foreground` when
///   hosted inside an embedded `Order::Middle` window.
/// - Respects `ui.is_enabled()` by disabling pointer interaction and pausing
///   auto-dismiss while a modal blocks the tab.
/// - When `persist` is `false` and `ui` is enabled, auto-dismisses after a
///   short timeout using a single `request_repaint_after` wakeup (no fade
///   animation so software-GL sessions stay idle).
/// - Hovering the toast pauses auto-dismiss; clicking it dismisses immediately
///   without entering Tab focus traversal.
pub fn show_status_toast(
    ui: &Ui,
    id: Id,
    anchor_rect: Rect,
    status_message: &mut Option<String>,
    tracker: &mut StatusToastTracker,
    palette: &Palette,
    persist: bool,
) {
    let Some(msg) = status_message.as_deref() else {
        tracker.reset();
        return;
    };
    if msg.trim().is_empty() {
        *status_message = None;
        tracker.reset();
        return;
    }

    let ctx = ui.ctx();
    let enabled = ui.is_enabled();
    let hold_open = persist || !enabled;
    let now = ctx.input(|i| i.time);
    let duration = toast_duration_secs(msg);
    let is_new =
        tracker.shown_text.as_deref() != Some(msg) || tracker.shown_generation != tracker.generation;
    if is_new {
        tracker.shown_text = Some(msg.to_owned());
        tracker.shown_generation = tracker.generation;
        tracker.was_hovered = false;
        tracker.expires_at = (!hold_open).then_some(now + duration);
    } else if hold_open {
        tracker.expires_at = None;
    } else {
        if tracker.was_hovered {
            // The pointer stayed hovered over the toast during the idle interval
            // since the last frame; extend the grace window before checking expiry
            // so moving or clicking after reading never dismisses before hit-testing.
            let min_exp = now + HOVER_RESUME_GRACE_SECS;
            tracker.expires_at = Some(tracker.expires_at.map_or(min_exp, |exp| exp.max(min_exp)));
        }
        if tracker.expires_at.is_none() {
            tracker.expires_at = Some(now + duration);
        }
    }

    if !hold_open {
        if let Some(exp) = tracker.expires_at {
            if now >= exp {
                *status_message = None;
                tracker.reset();
                return;
            }
        }
    }

    if !anchor_rect.is_positive() {
        return;
    }

    let margin_x = TOAST_MARGIN_X.min((anchor_rect.width() * 0.1).max(4.0));
    let margin_y = TOAST_MARGIN_Y.min((anchor_rect.height() * 0.1).max(4.0));
    let frame_margin = Margin {
        left: TOAST_INNER_MARGIN_LEFT,
        right: TOAST_INNER_MARGIN_RIGHT,
        top: TOAST_INNER_MARGIN_Y,
        bottom: TOAST_INNER_MARGIN_Y,
    };
    let pad_x = f32::from(frame_margin.left + frame_margin.right);
    let pad_y = f32::from(frame_margin.top + frame_margin.bottom);
    let max_outer_w = (anchor_rect.width() - margin_x * 2.0).clamp(0.0, TOAST_MAX_WIDTH);
    let max_outer_h = (anchor_rect.height() - margin_y * 2.0).max(0.0);
    let inner_max_w = (max_outer_w - pad_x).max(0.0);
    let inner_max_h = (max_outer_h - pad_y).max(0.0);

    // Pre-lay out both galleys with width and row caps so the toast fits cleanly
    // inside `anchor_rect` without overlapping window borders and positions at
    // the exact bottom-right coordinates without multi-frame pivot jumps.
    let (spacing_x, close_galley, msg_galley) = {
        let style = ctx.style();
        let font_id = TextStyle::Body.resolve(&style);
        let spacing_x = style.spacing.item_spacing.x;
        let (close_galley, msg_galley) = ctx.fonts_mut(|fonts| {
            let row_h = fonts.row_height(&font_id).max(12.0);
            let max_rows = ((inner_max_h / row_h).floor() as usize).clamp(1, TOAST_MAX_ROWS);
            let close_galley =
                fonts.layout_no_wrap("×".to_owned(), font_id.clone(), palette.muted);
            let max_text_w = (inner_max_w - close_galley.size().x.ceil() - spacing_x).max(1.0);
            let mut job = LayoutJob::single_section(
                msg.to_owned(),
                TextFormat::simple(font_id, palette.editor_text),
            );
            job.wrap = TextWrapping {
                max_width: max_text_w,
                max_rows,
                break_anywhere: false,
                overflow_character: Some('…'),
            };
            let msg_galley = fonts.layout_job(job);
            (close_galley, msg_galley)
        });
        (spacing_x, close_galley, msg_galley)
    };
    let elided = msg_galley.elided;
    let toast_w = msg_galley.size().x + spacing_x + close_galley.size().x + pad_x;
    let toast_h = msg_galley.size().y.max(close_galley.size().y) + pad_y;
    let top_left = Pos2::new(
        (anchor_rect.right() - margin_x - toast_w).max(anchor_rect.left() + margin_x),
        (anchor_rect.bottom() - margin_y - toast_h).max(anchor_rect.top() + margin_y),
    );

    let toast_order = if ui.layer_id().order >= Order::Middle {
        Order::Foreground
    } else {
        Order::Middle
    };
    let area_id = id.with("status_toast");
    let full_msg_for_tip = elided.then(|| msg.to_owned());
    let mut dismissed = false;
    let mut hovered = false;

    Area::new(area_id)
        .order(toast_order)
        .movable(false)
        .interactable(enabled)
        .fade_in(false)
        .fixed_pos(top_left)
        .constrain_to(anchor_rect)
        .show(ctx, |ui| {
            let frame = Frame::NONE
                .fill(palette.gutter_bg)
                .stroke(Stroke::new(1.0_f32, palette.gutter_border))
                .corner_radius(CornerRadius::same(TOAST_CORNER_RADIUS))
                .shadow(ui.visuals().popup_shadow)
                .inner_margin(frame_margin);

            let frame_resp = frame.show(ui, |ui| {
                ui.horizontal_top(|ui| {
                    ui.add(Label::new(msg_galley).selectable(false));
                    ui.add(Label::new(close_galley).selectable(false));
                });
            });

            let rect = frame_resp.response.rect;
            let accent_rect = Rect::from_min_max(
                Pos2::new(rect.left() + 1.0, rect.top() + 3.0),
                Pos2::new(rect.left() + 1.0 + TOAST_ACCENT_WIDTH, rect.bottom() - 3.0),
            );
            if accent_rect.is_positive() {
                ui.painter().rect_filled(
                    accent_rect,
                    CornerRadius::same(1),
                    palette.status_modified,
                );
            }

            if enabled {
                let dismiss_hint = if persist {
                    "Click to dismiss"
                } else {
                    "Click to dismiss (Esc)"
                };
                let tooltip = match full_msg_for_tip {
                    Some(full) => format!("{full}\n\n{dismiss_hint}"),
                    None => dismiss_hint.to_owned(),
                };
                // Use `Sense::CLICK` (without `FOCUSABLE`) so clicking dismisses the
                // toast without entering Tab focus traversal or taking keyboard focus.
                let click_resp = ui
                    .interact(rect, id.with("status_toast_click"), Sense::CLICK)
                    .on_hover_cursor(CursorIcon::PointingHand)
                    .on_hover_text(tooltip);
                hovered = click_resp.hovered();
                dismissed = click_resp.clicked();
            }
        });

    if dismissed {
        *status_message = None;
        tracker.reset();
        ctx.request_repaint();
    } else {
        tracker.was_hovered = enabled && hovered;
        if !hold_open {
            if hovered {
                // Keep the toast readable while hovered, then allow a short grace
                // period after the pointer leaves.
                let min_exp = now + HOVER_RESUME_GRACE_SECS;
                tracker.expires_at = Some(tracker.expires_at.map_or(min_exp, |exp| exp.max(min_exp)));
            } else if let Some(exp) = tracker.expires_at {
                let remaining = (exp - now).max(0.0);
                ctx.request_repaint_after(Duration::from_secs_f64(remaining));
            }
        }
    }
}

#[cfg(test)]
pub(crate) fn collect_rendered_text_rects(
    shapes: &[egui::epaint::ClippedShape],
) -> Vec<(String, Rect)> {
    fn visit(shape: &egui::epaint::Shape, out: &mut Vec<(String, Rect)>) {
        match shape {
            egui::epaint::Shape::Text(text) => {
                // Emit per-row glyph bounds (excluding `LayoutSection::leading_space`,
                // while preserving `placed.pos.x` for right-aligned galleys) so
                // wrapped labels inside `horizontal_wrapped` report true glyph rects
                // without false-positive intersections over preceding widgets.
                for placed in &text.galley.rows {
                    let s = placed.text().to_owned();
                    let row_rect = placed.rect();
                    let first_glyph_x = placed.glyphs.first().map_or(0.0, |g| g.pos.x);
                    let rect = Rect::from_min_max(
                        Pos2::new(row_rect.min.x + first_glyph_x, row_rect.min.y),
                        row_rect.max,
                    )
                    .translate(text.pos.to_vec2());
                    if !s.is_empty() && rect.is_positive() {
                        out.push((s, rect));
                    }
                }
            }
            egui::epaint::Shape::Vec(list) => {
                for item in list {
                    visit(item, out);
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    for cs in shapes {
        visit(&cs.shape, &mut out);
    }
    out
}

#[cfg(test)]
pub(crate) fn assert_no_text_overlap_or_overflow(
    texts: &[(String, Rect)],
    width: f32,
    label: &str,
) {
    assert!(!texts.is_empty(), "{label} (width={width}): expected rendered labels");
    for (text, rect) in texts {
        assert!(
            rect.left() >= -0.5 && rect.right() <= width + 1.0,
            "{label} (width={width}): text {text:?} rect {rect:?} overflowed viewport"
        );
    }
    for i in 0..texts.len() {
        for j in (i + 1)..texts.len() {
            let (a_text, a_rect) = &texts[i];
            let (b_text, b_rect) = &texts[j];
            assert!(
                !a_rect.intersect(*b_rect).is_positive(),
                "{label} (width={width}): texts {a_text:?} ({a_rect:?}) and {b_text:?} ({b_rect:?}) overlapped"
            );
        }
    }
}

/// Runs one frame, plus an immediate follow-up frame when `has_toast` is true
/// and egui requested a 0-delay repaint (e.g. a new `Area`'s first-frame sizing
/// pass).
#[cfg(test)]
pub(crate) fn run_with_toast_pass(
    ctx: &egui::Context,
    input: egui::RawInput,
    has_toast: impl Fn() -> bool,
    mut render: impl FnMut(&egui::Context),
) -> egui::FullOutput {
    let time = input.time;
    let screen_rect = input.screen_rect;
    let out = ctx.run(input, &mut render);
    let immediate_repaint = out
        .viewport_output
        .get(&egui::ViewportId::ROOT)
        .is_some_and(|v| v.repaint_delay.is_zero());
    if immediate_repaint && has_toast() {
        ctx.run(
            egui::RawInput {
                screen_rect,
                time,
                ..Default::default()
            },
            &mut render,
        )
    } else {
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::ThemeId;
    use eframe::egui::{Event, PointerButton, RawInput, vec2};

    struct ToastHarness {
        ctx: egui::Context,
        palette: Palette,
        id: Id,
        screen: Rect,
        msg: Option<String>,
        tracker: StatusToastTracker,
        persist: bool,
        enabled: bool,
    }

    impl ToastHarness {
        fn new(id_salt: &str, theme: ThemeId, size: [f32; 2], msg: &str) -> Self {
            Self {
                ctx: egui::Context::default(),
                palette: Palette::for_theme(theme),
                id: Id::new(id_salt),
                screen: Rect::from_min_size(Pos2::ZERO, vec2(size[0], size[1])),
                msg: Some(msg.to_owned()),
                tracker: StatusToastTracker::default(),
                persist: false,
                enabled: true,
            }
        }

        fn run(&mut self, time: f64, events: Vec<Event>) -> egui::FullOutput {
            let screen = self.screen;
            let id = self.id;
            let palette = self.palette.clone();
            let persist = self.persist;
            let enabled = self.enabled;
            let input = RawInput {
                screen_rect: Some(screen),
                time: Some(time),
                events,
                ..Default::default()
            };
            let out = self.ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.add_enabled_ui(enabled, |ui| {
                        let anchor = ui.available_rect_before_wrap();
                        show_status_toast(
                            ui,
                            id,
                            anchor,
                            &mut self.msg,
                            &mut self.tracker,
                            &palette,
                            persist,
                        );
                    });
                });
            });
            let immediate_repaint = out
                .viewport_output
                .get(&egui::ViewportId::ROOT)
                .is_some_and(|v| v.repaint_delay.is_zero());
            if immediate_repaint && self.msg.is_some() {
                self.ctx.run(
                    RawInput {
                        screen_rect: Some(screen),
                        time: Some(time),
                        ..Default::default()
                    },
                    |ctx| {
                        egui::CentralPanel::default().show(ctx, |ui| {
                            ui.add_enabled_ui(enabled, |ui| {
                                let anchor = ui.available_rect_before_wrap();
                                show_status_toast(
                                    ui,
                                    id,
                                    anchor,
                                    &mut self.msg,
                                    &mut self.tracker,
                                    &palette,
                                    persist,
                                );
                            });
                        });
                    },
                )
            } else {
                out
            }
        }
    }

    fn click_events(pos: Pos2) -> Vec<Event> {
        vec![
            Event::PointerMoved(pos),
            Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
            Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
        ]
    }

    #[test]
    fn toast_renders_bottom_right_and_auto_dismisses_after_timeout() {
        let mut h = ToastHarness::new(
            "toast_test",
            ThemeId::Dark,
            [800.0, 500.0],
            "Opened 3 tabs in background.",
        );

        let out0 = h.run(1.0, vec![]);
        let texts0 = collect_rendered_text_rects(&out0.shapes);
        let msg_rect = texts0
            .iter()
            .find(|(t, _)| t.contains("Opened 3 tabs in background."))
            .map(|(_, r)| *r)
            .expect("expected toast message to render");
        assert!(msg_rect.right() <= h.screen.right());
        assert!(msg_rect.bottom() <= h.screen.bottom());
        assert!(msg_rect.center().x > h.screen.center().x);
        assert!(msg_rect.center().y > h.screen.center().y);

        // Still visible just before expiration.
        let out1 = h.run(5.5, vec![]);
        assert!(h.msg.is_some());
        assert!(collect_rendered_text_rects(&out1.shapes)
            .iter()
            .any(|(t, _)| t.contains("Opened 3 tabs in background.")));

        // Expired after DEFAULT_TOAST_DURATION_SECS (1.0 + 5.0 = 6.0).
        let out2 = h.run(6.1, vec![]);
        assert!(h.msg.is_none());
        assert!(collect_rendered_text_rects(&out2.shapes).is_empty());
    }

    #[test]
    fn toast_bump_resets_timer_for_repeated_identical_message() {
        let mut h = ToastHarness::new(
            "toast_bump_test",
            ThemeId::Light,
            [600.0, 400.0],
            "Opened 2 tabs in background.",
        );

        let _ = h.run(1.0, vec![]);

        // Trigger the exact same message again at t=4.5.
        h.tracker.bump();
        let _ = h.run(4.5, vec![]);

        // Must still be visible at t=7.0 (past original t=6.0 expiry, before bumped t=9.5).
        let _ = h.run(7.0, vec![]);
        assert_eq!(h.msg.as_deref(), Some("Opened 2 tabs in background."));

        // Expires after bumped deadline.
        let _ = h.run(9.6, vec![]);
        assert!(h.msg.is_none());
    }

    #[test]
    fn stationary_hover_past_timeout_preserves_toast_and_grace_period() {
        let mut h = ToastHarness::new(
            "toast_stationary_hover",
            ThemeId::Dark,
            [600.0, 400.0],
            "Copied path",
        );

        let out0 = h.run(1.0, vec![]);
        let toast_pos = collect_rendered_text_rects(&out0.shapes)
            .iter()
            .find(|(t, _)| t.contains("Copied path"))
            .map(|(_, r)| r.center())
            .expect("expected toast label");

        // Move pointer onto the toast at t=2.0.
        let _ = h.run(2.0, vec![Event::PointerMoved(toast_pos)]);
        assert!(h.msg.is_some());

        // Pointer remains stationary well past DEFAULT_TOAST_DURATION_SECS (1.0 + 5.0 = 6.0),
        // then nudges 1px while still on the toast at t=12.0: must remain visible.
        let nudged = Pos2::new(toast_pos.x + 1.0, toast_pos.y);
        let out_nudge = h.run(12.0, vec![Event::PointerMoved(nudged)]);
        assert!(h.msg.is_some(), "stationary hover must not expire on nudge");
        assert!(collect_rendered_text_rects(&out_nudge.shapes)
            .iter()
            .any(|(t, _)| t.contains("Copied path")));

        // Move pointer away at t=20.0: must stay alive for the 2s resume grace period.
        let _ = h.run(20.0, vec![Event::PointerMoved(Pos2::new(10.0, 10.0))]);
        assert!(h.msg.is_some(), "leaving hovered toast should start grace period");
        let _ = h.run(21.5, vec![]);
        assert!(h.msg.is_some());
        let _ = h.run(22.1, vec![]);
        assert!(h.msg.is_none(), "toast should expire after grace period");
    }

    #[test]
    fn toast_click_dismisses_and_blocks_click_through_and_tab_focus() {
        let ctx = egui::Context::default();
        let palette = Palette::for_theme(ThemeId::Dark);
        let screen = Rect::from_min_size(Pos2::ZERO, vec2(600.0, 400.0));
        let mut msg = Some("Opened 3 tabs in background.".to_owned());
        let mut tracker = StatusToastTracker::default();
        let toast_id = Id::new("toast_focus_test");
        let toast_click_id = toast_id.with("status_toast_click");

        let mut underneath_clicked = false;
        let mut btn_id = Id::new("unset");
        let run = |time: f64,
                   events: Vec<Event>,
                   msg: &mut Option<String>,
                   tracker: &mut StatusToastTracker,
                   underneath_clicked: &mut bool,
                   btn_id: &mut Id| {
            ctx.run(
                RawInput {
                    screen_rect: Some(screen),
                    time: Some(time),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let full = ui.available_rect_before_wrap();
                        *btn_id = ui.button("Action").id;
                        let bg_resp = ui.interact(full, Id::new("bg_hit"), Sense::click());
                        if bg_resp.clicked() {
                            *underneath_clicked = true;
                        }
                        show_status_toast(ui, toast_id, full, msg, tracker, &palette, false);
                    });
                },
            )
        };

        // Frame 0 + Frame 1 for Area sizing pass.
        let _ = run(1.0, vec![], &mut msg, &mut tracker, &mut underneath_clicked, &mut btn_id);
        let out = run(1.0, vec![], &mut msg, &mut tracker, &mut underneath_clicked, &mut btn_id);
        let toast_pos = collect_rendered_text_rects(&out.shapes)
            .iter()
            .find(|(t, _)| t.contains("Opened 3 tabs in background."))
            .map(|(_, r)| r.center())
            .expect("expected toast label");

        // Tabbing repeatedly must never move keyboard focus onto the toast.
        ctx.memory_mut(|m| m.request_focus(btn_id));
        for _ in 0..4 {
            let _ = run(
                1.5,
                vec![Event::Key {
                    key: egui::Key::Tab,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                }],
                &mut msg,
                &mut tracker,
                &mut underneath_clicked,
                &mut btn_id,
            );
            assert_ne!(
                ctx.memory(|m| m.focused()),
                Some(toast_click_id),
                "Tab traversal must never focus the floating toast"
            );
        }

        // Hover past timeout, then click: click must hit the toast and NOT click through.
        let _ = run(
            2.0,
            vec![Event::PointerMoved(toast_pos)],
            &mut msg,
            &mut tracker,
            &mut underneath_clicked,
            &mut btn_id,
        );
        let _ = run(
            15.0,
            click_events(toast_pos),
            &mut msg,
            &mut tracker,
            &mut underneath_clicked,
            &mut btn_id,
        );

        assert!(msg.is_none(), "clicking toast should dismiss it");
        assert!(
            !underneath_clicked,
            "clicking toast must not click through to background content"
        );
        assert_ne!(
            ctx.memory(|m| m.focused()),
            Some(toast_click_id),
            "clicking toast must not give keyboard focus to the toast"
        );
    }

    #[test]
    fn disabled_ui_pauses_toast_expiry_and_blocks_interaction() {
        let mut h = ToastHarness::new(
            "toast_disabled_test",
            ThemeId::Dark,
            [600.0, 400.0],
            "Saved left.rs",
        );

        let out0 = h.run(1.0, vec![]);
        let toast_pos = collect_rendered_text_rects(&out0.shapes)
            .iter()
            .find(|(t, _)| t.contains("Saved left.rs"))
            .map(|(_, r)| r.center())
            .expect("expected toast label");

        // Simulate a modal disabling the tab UI.
        h.enabled = false;
        let _ = h.run(20.0, click_events(toast_pos));
        assert!(
            h.msg.is_some(),
            "disabled toast must neither expire nor dismiss on click"
        );

        // Re-enabling starts a fresh countdown.
        h.enabled = true;
        let _ = h.run(21.0, vec![]);
        assert!(h.msg.is_some());
        let _ = h.run(26.2, vec![]);
        assert!(h.msg.is_none());
    }

    #[test]
    fn persistent_toast_does_not_expire_until_persist_clears() {
        let mut h = ToastHarness::new(
            "toast_persist_test",
            ThemeId::Dark,
            [600.0, 400.0],
            "Fetching LFS object...",
        );
        h.persist = true;

        for t in [1.0, 20.0, 100.0] {
            let _ = h.run(t, vec![]);
            assert!(h.msg.is_some(), "persistent toast must not expire at t={t}");
        }

        // Once persist becomes false, countdown starts from current time.
        h.persist = false;
        let _ = h.run(101.0, vec![]);
        assert!(h.msg.is_some());
        let _ = h.run(106.5, vec![]);
        assert!(h.msg.is_none());
    }

    #[test]
    fn toast_clamps_long_multiline_messages_and_ignores_whitespace_only() {
        let mut h = ToastHarness::new(
            "toast_clamp_test",
            ThemeId::Light,
            [260.0, 140.0],
            "Line 1: very/long/nested/directory/path/to/file.rs\n\
             Line 2: error detail alpha\n\
             Line 3: error detail beta\n\
             Line 4: error detail gamma\n\
             Line 5: error detail delta\n\
             Line 6: error detail epsilon\n\
             Line 7: error detail zeta\n\
             Line 8: error detail eta",
        );

        for (w, height) in [(180.0, 140.0), (260.0, 160.0), (400.0, 400.0), (800.0, 400.0)] {
            h.screen = Rect::from_min_size(Pos2::ZERO, vec2(w, height));
            let out = h.run(1.0, vec![]);
            let texts = collect_rendered_text_rects(&out.shapes);
            assert!(!texts.is_empty(), "size={w}x{height}: expected toast text");
            for (text, rect) in &texts {
                assert!(
                    rect.left() >= -0.5 && rect.right() <= w + 1.0,
                    "size={w}x{height}: toast text {text:?} ({rect:?}) overflowed horizontally"
                );
                assert!(
                    rect.top() >= -0.5 && rect.bottom() <= height + 1.0,
                    "size={w}x{height}: toast text {text:?} ({rect:?}) overflowed vertically"
                );
            }
        }

        // Whitespace-only message is immediately cleared without rendering.
        h.msg = Some("   \n\t ".into());
        let out_ws = h.run(2.0, vec![]);
        assert!(h.msg.is_none());
        assert!(collect_rendered_text_rects(&out_ws.shapes).is_empty());
    }

    #[test]
    fn toolbar_trailing_wraps_cleanly_across_widths() {
        let ctx = egui::Context::default();
        let palette = Palette::for_theme(ThemeId::Light);
        let items = [
            ToolbarStatusItem {
                text: "3 selected",
                color: palette.muted,
            },
            ToolbarStatusItem {
                text: "12 mod, 4 left, 2 right, 9 same (3.4 ms)",
                color: palette.muted,
            },
        ];
        let mut saw_inline = false;
        let mut saw_wrapped = false;
        for width_i in (220..=1100).step_by(20) {
            let width = width_i as f32;
            let out = ctx.run(
                RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(width, 200.0))),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let trailing = ToolbarTrailing::body(&items);
                        let mut inline = false;
                        ui.horizontal_wrapped(|ui| {
                            let _ = ui.button("Refresh");
                            let _ = ui.button("Expand changed");
                            let _ = ui.button("Collapse all");
                            inline = trailing.try_show_inline(ui);
                        });
                        if !inline {
                            trailing.show_wrapped_row(ui);
                        }
                    });
                },
            );
            let texts = collect_rendered_text_rects(&out.shapes);
            assert_no_text_overlap_or_overflow(&texts, width, "toolbar_trailing");
            let collapse_rect = texts
                .iter()
                .find(|(t, _)| t == "Collapse all")
                .map(|(_, r)| *r)
                .unwrap();
            let summary_rect = texts
                .iter()
                .find(|(t, _)| t.contains("12 mod"))
                .map(|(_, r)| *r)
                .unwrap();
            if (summary_rect.center().y - collapse_rect.center().y).abs() < 4.0 {
                saw_inline = true;
                assert!(summary_rect.left() > collapse_rect.right());
            } else {
                saw_wrapped = true;
                assert!(summary_rect.top() >= collapse_rect.bottom() - 1.0);
            }
        }
        assert!(saw_inline && saw_wrapped);
    }
}
