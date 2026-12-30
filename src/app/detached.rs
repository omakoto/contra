//! Single-tab detached sub-windows rendered via egui immediate child viewports.
//!
//! Each detached tab lives in its own OS window without a tab bar. Closing the
//! detached window moves the tab back into the main window (preserving all
//! live state, edits, and workers), while actions that open new tabs always
//! target the main window.

use std::collections::{HashMap, HashSet, VecDeque};

use eframe::egui::{
    self, Align, CentralPanel, Key, Layout, Modifiers, TextStyle, TextWrapMode, TopBottomPanel,
    WidgetText, Window,
};

use crate::editor_pane::EditorViewOptions;
use crate::external_editor::ExternalEditorConfig;
use crate::filters::{active_file_filter_patterns, FileFilterRule};
use crate::settings::MIN_WINDOW_SIZE;
use crate::theme::Palette;

use super::titlebar::{
    apply_intercepted_border_resize, handle_system_menu_shortcut, handle_window_resize_borders,
    intercept_border_resize_raw_input, is_system_menu_open, non_primary_buttons_mask,
    show_custom_title_bar, titlebar_control_rects, titlebar_height, CustomTitlebarConfig,
    TitlebarAction, WindowDisplayState, WindowShortcutOutcome,
};
use super::{
    dispatch_alt_drag_request, focus_main_window, patterns_eq, poll_tab_entry_mutation,
    render_tab_entry, render_tab_entry_modal, show_tab_unsaved_dialog, surrender_focus_and_popups,
    AltDragFrameInput, AltDragState, ContraApp, Tab, TabCloseConfirmOutcome, TabEntry,
    TabFrameActions, TabRenderContext,
};

#[derive(Default)]
struct DetachedAltDragEntry {
    alt_drag: AltDragState,
    display: WindowDisplayState,
    last_screen_rect: Option<egui::Rect>,
    initial_non_primary_mask: u8,
    has_modal: bool,
    popup_rects: Vec<egui::Rect>,
    pending_border_resize: Option<egui::viewport::ResizeDirection>,
}

/// Intercepts `Alt + Primary` (window move), `Alt + Secondary` (3x3-grid
/// resize), and outer-border primary resize presses on immediate child
/// viewports before `PointerState::begin_pass` runs, since `eframe` only
/// invokes `App::raw_input_hook` for the root viewport.
///
/// Stores only snapshotted scalars/rects rather than an `egui::Context` handle
/// to avoid a permanent `Arc` reference cycle through `Context`'s plugin registry.
#[derive(Default)]
struct DetachedAltDragPlugin {
    enabled: bool,
    custom_titlebar: bool,
    bar_height: f32,
    entries: HashMap<egui::ViewportId, DetachedAltDragEntry>,
}

impl egui::Plugin for DetachedAltDragPlugin {
    fn debug_name(&self) -> &'static str {
        "contra::detached_alt_drag"
    }

    fn on_end_pass(&mut self, ctx: &egui::Context) {
        let vp_id = ctx.viewport_id();
        if vp_id == egui::ViewportId::ROOT {
            return;
        }
        let Some(entry) = self.entries.get_mut(&vp_id) else {
            return;
        };
        // Snapshot geometry, pointer buttons, and popup/modal layers while this
        // viewport is active, because `input_hook` runs before `begin_pass`
        // switches viewports and holds no `Context` reference.
        entry.last_screen_rect = Some(ctx.content_rect());
        entry.initial_non_primary_mask = ctx.input(|i| non_primary_buttons_mask(&i.pointer));
        let (has_modal, popup_rects) = ctx.memory(|m| {
            let has_modal = m.top_modal_layer().is_some();
            let rects = m
                .areas()
                .visible_layer_ids()
                .into_iter()
                .filter(|id| id.order > egui::Order::Background)
                .filter_map(|id| m.area_rect(id.id))
                .collect();
            (has_modal, rects)
        });
        entry.has_modal = has_modal;
        entry.popup_rects = popup_rects;
    }

    fn input_hook(&mut self, input: &mut egui::RawInput) {
        let vp_id = input.viewport_id;
        if vp_id == egui::ViewportId::ROOT || (!self.enabled && !self.custom_titlebar) {
            return;
        }
        let Some(entry) = self.entries.get_mut(&vp_id) else {
            return;
        };
        entry.pending_border_resize = None;
        let is_fullscreen = input
            .viewport()
            .fullscreen
            .unwrap_or(entry.display.is_fullscreen);
        let is_maximized = input
            .viewport()
            .maximized
            .unwrap_or(entry.display.is_maximized);
        let mut alt_drag_consumed = false;
        if self.enabled {
            let backend_focused = input.viewport().focused.unwrap_or(input.focused);
            alt_drag_consumed = entry.alt_drag.filter_events(
                &mut input.events,
                AltDragFrameInput {
                    modifiers: input.modifiers,
                    backend_focused,
                    time: input.time,
                    is_fullscreen,
                    is_maximized,
                },
            );
        }
        if self.custom_titlebar && !alt_drag_consumed && entry.alt_drag.pending.is_none() {
            let fallback_rect = entry.last_screen_rect.unwrap_or(egui::Rect::NOTHING);
            let has_modal = entry.has_modal;
            let popup_rects = &entry.popup_rects;
            if let Some(dir) = intercept_border_resize_raw_input(
                self.bar_height,
                input,
                fallback_rect,
                entry.initial_non_primary_mask,
                is_maximized,
                is_fullscreen,
                self.enabled,
                |pos| has_modal || popup_rects.iter().any(|r| r.contains(pos)),
            ) {
                entry.pending_border_resize = Some(dir);
            }
        }
    }
}

pub(super) struct DetachedTab {
    pub(super) entry: TabEntry,
    pub(super) viewport_id: egui::ViewportId,
    /// Initial inner size in egui points, snapshotted at detach time so
    /// `ViewportBuilder::patch` does not resize this window when the main
    /// window is resized or UI zoom changes.
    pub(super) initial_size: [f32; 2],
    /// Minimum inner size in egui points, snapshotted at detach time.
    pub(super) min_size: [f32; 2],
    pub(super) display: WindowDisplayState,
    /// True while this detached tab is showing its per-tab `Ctrl+W` unsaved
    /// confirmation modal.
    pub(super) pending_close: bool,
}

impl DetachedTab {
    pub(super) fn viewport_builder(&self, custom_titlebar: bool) -> egui::ViewportBuilder {
        let mut builder = egui::ViewportBuilder::default()
            .with_app_id(crate::icon::APP_ID)
            .with_title(self.entry.window_title.clone())
            .with_inner_size(self.initial_size)
            .with_min_inner_size(self.min_size)
            .with_decorations(!custom_titlebar);
        if let Some(app_icon) = crate::icon::window_icon() {
            builder = builder.with_icon(app_icon);
        }
        builder
    }

    fn has_modal_open(&self, app_pending_quit: bool) -> bool {
        app_pending_quit || self.pending_close || self.entry.kind.has_modal_open()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DetachedDisposition {
    Keep,
    Reattach,
    Close,
}

#[derive(Default)]
struct DetachedWindowActions {
    disposition: Option<DetachedDisposition>,
    tab_actions: TabFrameActions,
    new_tab: bool,
    restore_tab: bool,
    open_settings: bool,
    toggle_settings: bool,
    open_shortcuts: bool,
    request_quit: bool,
    file_filters_changed: bool,
}

/// Aggregated outcomes from rendering all detached windows during one frame.
#[derive(Default)]
pub(super) struct DetachedFrameSummary {
    pub(super) tab_actions: Vec<TabFrameActions>,
    pub(super) file_filters_changed_by: Option<u64>,
    pub(super) new_tab_count: usize,
    pub(super) restore_tab_count: usize,
    pub(super) open_settings: bool,
    pub(super) toggle_settings: bool,
    pub(super) open_shortcuts: bool,
    pub(super) request_quit: bool,
    pub(super) state_changed: bool,
}

#[derive(Clone, Copy)]
enum DetachedShortcut {
    Quit,
    NewTab,
    CloseTab,
    RestoreTab,
    ReattachTab,
    ToggleFullscreen,
    ToggleMaximize,
    ToggleSettings,
    OpenShortcuts,
}

fn consume_detached_shortcut(ctx: &egui::Context) -> Option<DetachedShortcut> {
    const NONE: Modifiers = Modifiers::NONE;
    const CMD: Modifiers = Modifiers::COMMAND;
    const ALT: Modifiers = Modifiers::ALT;
    const CMD_SHIFT: Modifiers = Modifiers::COMMAND.plus(Modifiers::SHIFT);
    #[cfg(target_os = "macos")]
    const SETTINGS_SHORTCUT: (Modifiers, Key, DetachedShortcut) =
        (CMD, Key::Comma, DetachedShortcut::ToggleSettings);
    #[cfg(not(target_os = "macos"))]
    const SETTINGS_SHORTCUT: (Modifiers, Key, DetachedShortcut) =
        (ALT, Key::S, DetachedShortcut::ToggleSettings);
    const BINDINGS: &[(Modifiers, Key, DetachedShortcut)] = &[
        (CMD, Key::Q, DetachedShortcut::Quit),
        (CMD, Key::N, DetachedShortcut::NewTab),
        (CMD, Key::W, DetachedShortcut::CloseTab),
        (CMD_SHIFT, Key::T, DetachedShortcut::RestoreTab),
        (ALT, Key::Enter, DetachedShortcut::ReattachTab),
        (NONE, Key::F11, DetachedShortcut::ToggleFullscreen),
        (ALT, Key::X, DetachedShortcut::ToggleMaximize),
        SETTINGS_SHORTCUT,
        (CMD_SHIFT, Key::Slash, DetachedShortcut::OpenShortcuts),
        (CMD_SHIFT, Key::Questionmark, DetachedShortcut::OpenShortcuts),
        (CMD, Key::Questionmark, DetachedShortcut::OpenShortcuts),
    ];
    ctx.input_mut(|i| crate::consume_exact_binding(i, BINDINGS))
}

fn snapshot_file_filters(rules: &[FileFilterRule]) -> Vec<String> {
    active_file_filter_patterns(rules)
        .into_iter()
        .map(str::to_owned)
        .collect()
}

fn file_filters_changed(before: &[String], current: &[FileFilterRule]) -> bool {
    let after = active_file_filter_patterns(current);
    !patterns_eq(&after, before)
}

/// Computes `(initial_size, min_size)` in egui points for a newly detached
/// viewport. `egui_winit` multiplies `ViewportBuilder` sizes by `zoom_factor`,
/// whereas `settings.window_size` and `MIN_WINDOW_SIZE` are stored unzoomed.
pub(super) fn detached_viewport_sizes(
    window_size: [f32; 2],
    zoom_factor: f32,
) -> ([f32; 2], [f32; 2]) {
    let zoom = if zoom_factor.is_finite() && zoom_factor > 0.0 {
        zoom_factor
    } else {
        1.0
    };
    let min_size = [MIN_WINDOW_SIZE[0] / zoom, MIN_WINDOW_SIZE[1] / zoom];
    let initial_size = [
        (window_size[0] / zoom).max(min_size[0]),
        (window_size[1] / zoom).max(min_size[1]),
    ];
    (initial_size, min_size)
}

impl ContraApp {
    /// Detaches the tab at `index` from the main window into its own dedicated
    /// single-tab window. Refuses to detach when the main window has only one
    /// tab left.
    pub(super) fn detach_tab(&mut self, ctx: &egui::Context, index: usize) {
        if self.allow_close || self.tabs.len() <= 1 || index >= self.tabs.len() {
            return;
        }
        surrender_focus_and_popups(ctx);
        if self.tab_drag.take().is_some() {
            ctx.stop_dragging();
        }

        let mut entry = self.tabs.remove(index);
        if self.pending_close_id == Some(entry.id) {
            self.pending_close_id = None;
        }
        if index < self.active {
            self.active -= 1;
        } else if self.active >= self.tabs.len() {
            self.active = self.tabs.len() - 1;
        }
        self.activate_current_tab(ctx);

        // Materialize deferred background tabs immediately so the detached
        // window renders live content right away.
        self.materialize_tab_entry(ctx, &mut entry);
        if let Tab::FileDiff(file_tab) = &mut entry.kind {
            file_tab.request_focus();
        }

        let seq = self.next_detached_viewport_seq;
        self.next_detached_viewport_seq += 1;
        let viewport_id = egui::ViewportId::from_hash_of(("contra_detached_viewport", seq));
        let (initial_size, min_size) =
            detached_viewport_sizes(self.settings.window_size, ctx.zoom_factor());

        self.detached.push(DetachedTab {
            entry,
            viewport_id,
            initial_size,
            min_size,
            display: WindowDisplayState::default(),
            pending_close: false,
        });
        self.debug_assert_tab_order_invariant();
        ctx.request_repaint();
    }

    /// Moves a detached tab back into the main window at its remembered
    /// position in the tab strip. Activates it unless a main-window modal is
    /// currently open (so an active confirmation or Save As dialog in the main
    /// window is never hidden or reassigned).
    pub(super) fn reattach_tab(&mut self, ctx: &egui::Context, entry: TabEntry) {
        let activate = !self.has_modal_open();
        let insert_idx = self.reattach_insert_index(entry.id);
        self.tabs.insert(insert_idx, entry);
        if activate {
            surrender_focus_and_popups(ctx);
            self.active = insert_idx;
            self.activate_current_tab(ctx);
        } else if insert_idx <= self.active && self.tabs.len() > 1 {
            self.active += 1;
        }
        focus_main_window(ctx);
        ctx.request_repaint();
    }

    /// Renders all detached single-tab windows and returns aggregated actions
    /// targeting the main window (opening new tabs, toggling Settings, etc.).
    pub(super) fn show_detached_windows(
        &mut self,
        ctx: &egui::Context,
        palette: &Palette,
        editor_view_opts: EditorViewOptions,
        external_editor: &ExternalEditorConfig,
    ) -> DetachedFrameSummary {
        let mut summary = DetachedFrameSummary::default();
        if self.detached.is_empty() || self.allow_close {
            return summary;
        }

        let alt_drag_plugin = ctx.plugin_or_default::<DetachedAltDragPlugin>();
        let mut detached_list: VecDeque<DetachedTab> = std::mem::take(&mut self.detached).into();
        let mut survivors: Vec<DetachedTab> = Vec::with_capacity(detached_list.len());
        let mut to_reattach = Vec::new();
        let mut closed_dirty_docs = Vec::new();

        let topmost_embedded_tab_id = ctx
            .memory(|m| {
                m.layer_ids()
                    .filter_map(|layer| {
                        detached_list
                            .iter()
                            .find(|d| {
                                layer
                                    == egui::LayerId::new(
                                        egui::Order::Middle,
                                        egui::Id::new(("detached_embedded", d.entry.id)),
                                    )
                            })
                            .map(|d| d.entry.id)
                    })
                    .last()
            })
            .or_else(|| detached_list.back().map(|d| d.entry.id));

        let bar_height = titlebar_height(ctx);
        while let Some(mut detached) = detached_list.pop_front() {
            let builder = detached.viewport_builder(self.custom_titlebar);
            let viewport_id = detached.viewport_id;
            let tab_id = detached.entry.id;
            let title_before = detached.entry.window_title.clone();
            let tab_title_before = detached.entry.kind.title();
            let initial_mask = ctx.input_for(viewport_id, |i| non_primary_buttons_mask(&i.pointer));
            let other_editable_docs = Self::collect_editable_doc_ids(
                self.tabs
                    .iter()
                    .chain(survivors.iter().map(|d| &d.entry))
                    .chain(to_reattach.iter())
                    .chain(detached_list.iter().map(|d| &d.entry)),
                Some(tab_id),
            );

            {
                let mut plugin = alt_drag_plugin.lock();
                plugin.enabled = self.alt_drag.enabled;
                plugin.custom_titlebar = self.custom_titlebar;
                plugin.bar_height = bar_height;
                let entry = plugin.entries.entry(viewport_id).or_default();
                entry.display = detached.display;
                entry.initial_non_primary_mask = initial_mask;
            }

            let actions = ctx.show_viewport_immediate(viewport_id, builder, |vp_ctx, class| {
                self.render_detached_viewport(
                    vp_ctx,
                    class,
                    &mut detached,
                    &other_editable_docs,
                    topmost_embedded_tab_id,
                    palette,
                    editor_view_opts,
                    external_editor,
                )
            });

            if detached.entry.window_title != title_before
                || detached.entry.kind.title() != tab_title_before
            {
                summary.state_changed = true;
            }
            if actions.file_filters_changed {
                summary.file_filters_changed_by = Some(tab_id);
            }
            if actions.new_tab {
                summary.new_tab_count += 1;
            }
            if actions.restore_tab {
                summary.restore_tab_count += 1;
            }
            summary.open_settings |= actions.open_settings;
            summary.toggle_settings |= actions.toggle_settings;
            summary.open_shortcuts |= actions.open_shortcuts;
            summary.request_quit |= actions.request_quit;

            let launched_from_detached_launcher = actions.tab_actions.launched.is_some();
            if actions.tab_actions.has_any() {
                summary.tab_actions.push(actions.tab_actions);
                summary.state_changed = true;
            }

            // Launching from a detached Launcher opens the target in the main
            // window and closes the temporary launcher window.
            let disposition = actions.disposition.unwrap_or(if launched_from_detached_launcher {
                DetachedDisposition::Close
            } else {
                DetachedDisposition::Keep
            });

            match disposition {
                DetachedDisposition::Keep => survivors.push(detached),
                DetachedDisposition::Reattach => {
                    to_reattach.push(detached.entry);
                    summary.state_changed = true;
                }
                DetachedDisposition::Close => {
                    if let Tab::FileDiff(ft) = &detached.entry.kind {
                        closed_dirty_docs.extend(ft.dirty_doc_ids());
                    }
                    self.record_closed_tab(detached.entry);
                    summary.state_changed = true;
                }
            }
        }

        self.detached = survivors;
        {
            let live_vps: HashSet<egui::ViewportId> =
                self.detached.iter().map(|d| d.viewport_id).collect();
            alt_drag_plugin
                .lock()
                .entries
                .retain(|vp_id, _| live_vps.contains(vp_id));
        }
        for entry in to_reattach {
            self.reattach_tab(ctx, entry);
        }
        // Run discarded-buffer cleanup after reattaching so buffers kept alive
        // by a tab reattaching on the same frame are not falsely evicted.
        self.cleanup_discarded_buffers(ctx, closed_dirty_docs);
        self.debug_assert_tab_order_invariant();
        if summary.state_changed
            || summary.new_tab_count > 0
            || summary.restore_tab_count > 0
            || summary.open_settings
            || summary.toggle_settings
            || summary.open_shortcuts
            || summary.request_quit
        {
            ctx.request_repaint();
        }
        summary
    }

    #[allow(clippy::too_many_arguments)]
    fn render_detached_viewport(
        &mut self,
        ctx: &egui::Context,
        class: egui::ViewportClass,
        detached: &mut DetachedTab,
        other_editable_docs: &HashSet<u64>,
        topmost_embedded_tab_id: Option<u64>,
        palette: &Palette,
        editor_view_opts: EditorViewOptions,
        external_editor: &ExternalEditorConfig,
    ) -> DetachedWindowActions {
        let actions = match class {
            egui::ViewportClass::Embedded => self.render_detached_embedded(
                ctx,
                detached,
                topmost_embedded_tab_id == Some(detached.entry.id),
                palette,
                editor_view_opts,
                external_editor,
            ),
            _ => self.render_detached_immediate(
                ctx,
                detached,
                other_editable_docs,
                palette,
                editor_view_opts,
                external_editor,
            ),
        };
        if matches!(
            actions.disposition,
            Some(DetachedDisposition::Reattach | DetachedDisposition::Close)
        ) {
            surrender_focus_and_popups(ctx);
        }
        actions
    }

    fn handle_detached_shortcuts(
        &mut self,
        ctx: &egui::Context,
        scope_id: egui::Id,
        detached: &mut DetachedTab,
        other_editable_docs: &HashSet<u64>,
        actions: &mut DetachedWindowActions,
    ) -> WindowShortcutOutcome {
        if self.custom_titlebar && handle_system_menu_shortcut(ctx, scope_id) {
            return WindowShortcutOutcome {
                open_system_menu: true,
                suppress_resize: false,
            };
        }
        let Some(shortcut) = consume_detached_shortcut(ctx) else {
            return WindowShortcutOutcome::default();
        };
        let mut suppress_resize = false;
        match shortcut {
            DetachedShortcut::Quit => {
                actions.request_quit = true;
                suppress_resize = true;
            }
            DetachedShortcut::NewTab => actions.new_tab = true,
            DetachedShortcut::CloseTab => {
                surrender_focus_and_popups(ctx);
                if self.request_close_detached_tab(ctx, detached, other_editable_docs) {
                    actions.disposition = Some(DetachedDisposition::Close);
                }
                suppress_resize = actions.disposition.is_some() || detached.pending_close;
            }
            DetachedShortcut::RestoreTab => actions.restore_tab = true,
            DetachedShortcut::ReattachTab => {
                surrender_focus_and_popups(ctx);
                actions.disposition = Some(DetachedDisposition::Reattach);
                suppress_resize = true;
            }
            DetachedShortcut::ToggleFullscreen => {
                let entering = !detached.display.is_fullscreen(ctx);
                crate::context_menu::close_any(ctx);
                detached.display.toggle_fullscreen(ctx);
                suppress_resize = entering;
            }
            DetachedShortcut::ToggleMaximize => {
                let entering =
                    detached.display.is_fullscreen(ctx) || !detached.display.is_maximized(ctx);
                crate::context_menu::close_any(ctx);
                detached.display.toggle_maximize(ctx);
                suppress_resize = entering;
            }
            DetachedShortcut::ToggleSettings => actions.toggle_settings = true,
            DetachedShortcut::OpenShortcuts => actions.open_shortcuts = true,
        }
        WindowShortcutOutcome {
            open_system_menu: false,
            suppress_resize,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn show_detached_custom_titlebar(
        &mut self,
        ctx: &egui::Context,
        scope_id: egui::Id,
        detached: &mut DetachedTab,
        open_system_menu: bool,
        resize_started: bool,
        allow_settings: bool,
        actions: &mut DetachedWindowActions,
    ) {
        let outcome = show_custom_title_bar(
            ctx,
            CustomTitlebarConfig {
                scope_id,
                title: &detached.entry.window_title,
                is_fullscreen: detached.display.is_fullscreen(ctx),
                is_maximized: detached.display.is_maximized(ctx),
                hide_text: false,
                open_system_menu,
                resize_started,
                allow_settings,
                close_tooltip: "Move back to main window (Alt+Enter)",
                close_menu_label: "Move back to main window",
                close_menu_shortcut: Some("Alt+Enter"),
            },
        );
        if !self.allow_close {
            match outcome.action {
                Some(TitlebarAction::Restore) => detached.display.restore(ctx),
                Some(TitlebarAction::Minimize) => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                }
                Some(TitlebarAction::Maximize) => detached.display.maximize(ctx),
                Some(TitlebarAction::ToggleMaximize) => detached.display.toggle_maximize(ctx),
                Some(TitlebarAction::ToggleFullscreen) => detached.display.toggle_fullscreen(ctx),
                Some(TitlebarAction::OpenSettings) if allow_settings => {
                    actions.open_settings = true;
                }
                Some(TitlebarAction::Close) if !self.pending_quit => {
                    actions.disposition = Some(DetachedDisposition::Reattach);
                }
                Some(TitlebarAction::StartDrag) => {
                    notify_detached_compositor_drag(ctx, detached.viewport_id);
                    ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
                }
                _ => {}
            }
        }
        let _ = outcome.controls_rects;
    }

    fn render_detached_modals(
        &mut self,
        ctx: &egui::Context,
        detached: &mut DetachedTab,
        palette: &Palette,
        editor_view_opts: EditorViewOptions,
        external_editor: &ExternalEditorConfig,
        actions: &mut DetachedWindowActions,
    ) {
        if self.pending_quit {
            return;
        }
        if !detached.pending_close {
            let render_ctx = TabRenderContext {
                settings: &mut self.settings,
                font_catalog: &self.font_catalog,
                palette,
                font_generation: self.font_generation,
                editor_view_opts,
                external_editor,
            };
            render_tab_entry_modal(ctx, &mut detached.entry, &render_ctx);
        } else if self.show_detached_unsaved_dialog(ctx, detached) {
            actions.disposition = Some(DetachedDisposition::Close);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_detached_immediate(
        &mut self,
        ctx: &egui::Context,
        detached: &mut DetachedTab,
        other_editable_docs: &HashSet<u64>,
        palette: &Palette,
        editor_view_opts: EditorViewOptions,
        external_editor: &ExternalEditorConfig,
    ) -> DetachedWindowActions {
        let mut actions = DetachedWindowActions::default();

        // Closing a detached OS window moves the tab back to the main window
        // instead of discarding it.
        if ctx.input(|i| i.viewport().close_requested()) && !self.pending_quit && !self.allow_close {
            actions.disposition = Some(DetachedDisposition::Reattach);
        }

        let scope_id = egui::Id::new(("detached_titlebar", detached.entry.id));
        let ime_active_before = detached.entry.kind.has_active_ime_preedit()
            || crate::editor_pane::ctx_has_ime_activity(ctx);
        let modal_open_before = detached.has_modal_open(self.pending_quit);
        let shortcut_outcome = if actions.disposition.is_none()
            && !modal_open_before
            && !self.allow_close
            && !ime_active_before
        {
            self.handle_detached_shortcuts(
                ctx,
                scope_id,
                detached,
                other_editable_docs,
                &mut actions,
            )
        } else {
            WindowShortcutOutcome::default()
        };
        let open_system_menu = shortcut_outcome.open_system_menu;

        let (resize_cursor, resize_started) = if self.custom_titlebar {
            let intercepted = take_pending_detached_border_resize(ctx, detached.viewport_id);
            let is_maximized = detached.display.is_maximized(ctx);
            let is_fullscreen = detached.display.is_fullscreen(ctx);
            let can_start = !shortcut_outcome.suppress_resize
                && !self.allow_close
                && !actions.request_quit
                && !detached.pending_close
                && actions.disposition.is_none()
                && !is_maximized
                && !is_fullscreen
                && !ctx.input(|i| i.viewport().close_requested());
            let controls_rects =
                titlebar_control_rects(ctx, ctx.content_rect(), is_maximized, is_fullscreen);
            let mut outcome = handle_window_resize_borders(
                ctx,
                scope_id,
                is_maximized,
                is_fullscreen,
                !can_start || intercepted.is_some(),
                controls_rects,
            );
            if let Some(dir) = intercepted {
                if can_start {
                    apply_intercepted_border_resize(ctx, dir, &mut outcome);
                    notify_detached_compositor_drag(ctx, detached.viewport_id);
                }
            } else if outcome.started {
                notify_detached_compositor_drag(ctx, detached.viewport_id);
            }
            (outcome.cursor, outcome.started)
        } else {
            (None, false)
        };

        if self.custom_titlebar {
            self.show_detached_custom_titlebar(
                ctx,
                scope_id,
                detached,
                open_system_menu,
                resize_started,
                !modal_open_before && !self.has_modal_open(),
                &mut actions,
            );
        }

        let modal_open = detached.has_modal_open(self.pending_quit);
        let tab_title = detached.entry.kind.title();
        let top_bar_id = egui::Id::new(("detached_top_bar", detached.entry.id));
        TopBottomPanel::top(top_bar_id).show(ctx, |ui| {
            ui.add_enabled_ui(!modal_open, |ui| {
                if show_detached_top_bar(ui, &tab_title) {
                    actions.disposition = Some(DetachedDisposition::Reattach);
                }
            });
        });

        let tab_shortcuts_enabled =
            !modal_open && !self.allow_close && !(self.custom_titlebar && is_system_menu_open(ctx, scope_id));
        let filters_before = snapshot_file_filters(&self.settings.file_filters);

        CentralPanel::default().show(ctx, |ui| {
            ui.add_enabled_ui(!modal_open, |ui| {
                let mut render_ctx = TabRenderContext {
                    settings: &mut self.settings,
                    font_catalog: &self.font_catalog,
                    palette,
                    font_generation: self.font_generation,
                    editor_view_opts,
                    external_editor,
                };
                actions.tab_actions = render_tab_entry(
                    ui,
                    &mut detached.entry,
                    &mut render_ctx,
                    &mut self.markdown_cache,
                    tab_shortcuts_enabled,
                );
            });
        });

        actions.file_filters_changed =
            file_filters_changed(&filters_before, &self.settings.file_filters);

        self.render_detached_modals(
            ctx,
            detached,
            palette,
            editor_view_opts,
            external_editor,
            &mut actions,
        );

        if !self.allow_close
            && !ime_active_before
            && !detached.entry.kind.has_active_ime_preedit()
        {
            self.handle_zoom_shortcuts(ctx);
        }

        if let Some(cursor) = resize_cursor {
            ctx.set_cursor_icon(cursor);
        }

        if let Some(request) = take_pending_detached_alt_drag(ctx, detached.viewport_id) {
            if actions.disposition.is_none() {
                dispatch_alt_drag_request(
                    ctx,
                    request,
                    self.allow_close,
                    detached.display.is_fullscreen(ctx),
                    detached.display.is_maximized(ctx),
                );
            }
        }

        actions
    }

    /// Fallback for backends without native multi-viewport support (including
    /// headless unit tests that do not install an immediate viewport renderer).
    #[allow(clippy::too_many_arguments)]
    fn render_detached_embedded(
        &mut self,
        ctx: &egui::Context,
        detached: &mut DetachedTab,
        is_topmost_embedded: bool,
        palette: &Palette,
        editor_view_opts: EditorViewOptions,
        external_editor: &ExternalEditorConfig,
    ) -> DetachedWindowActions {
        let mut actions = DetachedWindowActions::default();
        let modal_open = detached.has_modal_open(self.pending_quit);
        let tab_title = detached.entry.kind.title();
        let mut open = true;
        let filters_before = snapshot_file_filters(&self.settings.file_filters);

        let root_shortcuts_blocked = self.has_modal_open()
            || self.settings_dialog.open
            || self.allow_close
            || self.is_tab_menu_open(ctx)
            || self.is_system_menu_open(ctx)
            || self.tab_drag.is_some();

        Window::new(&detached.entry.window_title)
            .id(egui::Id::new(("detached_embedded", detached.entry.id)))
            .open(&mut open)
            .min_size(detached.min_size)
            .default_size(detached.initial_size)
            .show(ctx, |ui| {
                ui.add_enabled_ui(!modal_open, |ui| {
                    if show_detached_top_bar(ui, &tab_title) {
                        actions.disposition = Some(DetachedDisposition::Reattach);
                    }
                    ui.separator();
                    let embedded_shortcuts_enabled =
                        !modal_open && !root_shortcuts_blocked && is_topmost_embedded;
                    let mut render_ctx = TabRenderContext {
                        settings: &mut self.settings,
                        font_catalog: &self.font_catalog,
                        palette,
                        font_generation: self.font_generation,
                        editor_view_opts,
                        external_editor,
                    };
                    actions.tab_actions = render_tab_entry(
                        ui,
                        &mut detached.entry,
                        &mut render_ctx,
                        &mut self.markdown_cache,
                        embedded_shortcuts_enabled,
                    );
                });
            });

        if !open && !self.pending_quit && !self.allow_close {
            actions.disposition = Some(DetachedDisposition::Reattach);
        }
        actions.file_filters_changed =
            file_filters_changed(&filters_before, &self.settings.file_filters);

        self.render_detached_modals(
            ctx,
            detached,
            palette,
            editor_view_opts,
            external_editor,
            &mut actions,
        );
        actions
    }

    /// Handles `Ctrl+W` inside a detached window. Returns `true` when the tab
    /// can be closed immediately without showing a confirmation dialog.
    fn request_close_detached_tab(
        &mut self,
        ctx: &egui::Context,
        detached: &mut DetachedTab,
        other_editable_docs: &HashSet<u64>,
    ) -> bool {
        poll_tab_entry_mutation(ctx, &mut detached.entry);
        if detached.entry.kind.has_active_mutation() {
            detached.entry.kind.notify_close_blocked_by_mutation();
            ctx.request_repaint();
            return false;
        }
        if let Tab::GitLog(log_tab) = &mut detached.entry.kind {
            log_tab.sync_external_amend_file();
        }
        if Self::tab_has_exclusive_unsaved_against(&detached.entry, other_editable_docs) {
            detached.pending_close = true;
            ctx.request_repaint();
            false
        } else {
            true
        }
    }

    /// Shows the per-tab unsaved-changes confirmation modal inside a detached
    /// window. Returns `true` when the tab should now be closed.
    fn show_detached_unsaved_dialog(
        &mut self,
        ctx: &egui::Context,
        detached: &mut DetachedTab,
    ) -> bool {
        match show_tab_unsaved_dialog(ctx, &mut detached.entry) {
            TabCloseConfirmOutcome::Pending => false,
            TabCloseConfirmOutcome::Close => {
                detached.pending_close = false;
                true
            }
            TabCloseConfirmOutcome::SaveFailed | TabCloseConfirmOutcome::Cancelled => {
                detached.pending_close = false;
                if let Tab::FileDiff(tab) = &mut detached.entry.kind {
                    tab.request_focus();
                }
                ctx.request_repaint();
                false
            }
        }
    }
}

fn notify_detached_compositor_drag(ctx: &egui::Context, vp_id: egui::ViewportId) {
    if let Some(plugin) = ctx.plugin_opt::<DetachedAltDragPlugin>() {
        if let Some(entry) = plugin.lock().entries.get_mut(&vp_id) {
            entry.alt_drag.on_compositor_drag_started();
        }
    }
}

fn take_pending_detached_border_resize(
    ctx: &egui::Context,
    vp_id: egui::ViewportId,
) -> Option<egui::viewport::ResizeDirection> {
    ctx.plugin_opt::<DetachedAltDragPlugin>()?
        .lock()
        .entries
        .get_mut(&vp_id)?
        .pending_border_resize
        .take()
}

fn take_pending_detached_alt_drag(
    ctx: &egui::Context,
    vp_id: egui::ViewportId,
) -> Option<super::AltDragRequest> {
    ctx.plugin_opt::<DetachedAltDragPlugin>()?
        .lock()
        .entries
        .get_mut(&vp_id)?
        .alt_drag
        .pending
        .take()
}

/// Renders the slim top bar inside a detached window with the tab title and
/// the "Move to main window" button. Returns `true` if the user clicked the
/// move-back button.
fn show_detached_top_bar(ui: &mut egui::Ui, tab_title: &str) -> bool {
    let mut reattach = false;
    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
        if ui
            .button("Move to main window")
            .on_hover_text("Move this tab back to the main window (Alt+Enter)")
            .clicked()
        {
            reattach = true;
        }
        ui.separator();
        let avail_w = ui.available_width().max(0.0);
        ui.allocate_ui_with_layout(
            egui::vec2(avail_w, ui.spacing().interact_size.y),
            Layout::left_to_right(Align::Center),
            |ui| {
                let galley = WidgetText::from(tab_title).into_galley(
                    ui,
                    Some(TextWrapMode::Truncate),
                    avail_w,
                    TextStyle::Body,
                );
                let elided = galley.elided;
                let resp = ui.add(egui::Label::new(galley).selectable(false));
                if elided {
                    resp.on_hover_text(tab_title);
                }
            },
        );
    });
    reattach
}
