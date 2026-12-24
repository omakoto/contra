//! Lets the windows of one process work together: moving tabs between them, opening new
//! ones, and sharing settings changes and the updater.
//!
//! Each window is a [`ContraApp`] of its own and only runs while it is drawn, so windows
//! leave things in each other's inbox in the [`WindowHub`] instead of calling each other.
//! Everything here runs on the event loop's thread.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;

use eframe::egui::{self, Pos2};

use crate::diff_engine::WhitespaceMode;
use crate::fonts::{spawn_startup_font_load, FontSlot, FontState};
use crate::self_update::UpdateManager;
use crate::settings::{LoadedSettings, Settings, MIN_WINDOW_SIZE};

use super::{
    effective_zoom, sanitize_ui_zoom, surrender_focus_and_popups, ContraApp, LaunchTarget,
    StartupPrefetch, Tab, TabEntry,
};

/// Creates the contents of a window once its OpenGL context is ready.
pub type CreateApp = Box<dyn FnOnce(&eframe::CreationContext<'_>) -> ContraApp>;

/// A window that the event loop should open.
pub struct WindowRequest {
    pub id: u64,
    pub viewport: egui::ViewportBuilder,
    pub create: CreateApp,
}

/// A settings change made in one window. The other windows apply only the fields that
/// differ between `before` and `after`.
#[derive(Clone)]
struct SettingsChange {
    before: Rc<Settings>,
    after: Rc<Settings>,
    /// Set when the whitespace mode was picked in Settings, where it also applies to tabs
    /// that are already open. A diff toolbar changes only its own tab.
    whitespace_for_open_tabs: Option<WhitespaceMode>,
}

struct WindowRecord {
    id: u64,
    /// The window this one was opened from.
    origin: Option<u64>,
    /// `None` until the window has opened.
    ctx: Option<egui::Context>,
    label: String,
    closing: bool,
    tabs: Vec<TabEntry>,
    settings: Vec<SettingsChange>,
}

#[derive(Default)]
struct HubState {
    next_id: Cell<u64>,
    windows: RefCell<Vec<WindowRecord>>,
    requests: RefCell<VecDeque<WindowRequest>>,
    /// How many more windows the event loop can open.
    free_slots: Cell<usize>,
    updates: Rc<RefCell<UpdateManager>>,
}

/// The state shared by all windows of the process.
#[derive(Clone, Default)]
pub struct WindowHub(Rc<HubState>);

impl WindowHub {
    /// Registers a window that is about to be opened. `origin` is the window it was opened
    /// from, which gets the tabs back if that fails.
    pub fn add_window(&self, origin: Option<u64>) -> WindowHandle {
        let id = self.0.next_id.get();
        self.0.next_id.set(id + 1);
        self.0.windows.borrow_mut().push(WindowRecord {
            id,
            origin,
            ctx: None,
            label: String::new(),
            closing: false,
            tabs: Vec::new(),
            settings: Vec::new(),
        });
        WindowHandle {
            hub: self.clone(),
            id,
        }
    }

    /// Whether window `id` is open or still being opened.
    pub fn contains(&self, id: u64) -> bool {
        self.0.windows.borrow().iter().any(|w| w.id == id)
    }

    pub fn request_window(&self, request: WindowRequest) {
        self.0.requests.borrow_mut().push_back(request);
    }

    pub fn take_request(&self) -> Option<WindowRequest> {
        self.0.requests.borrow_mut().pop_front()
    }

    pub fn has_requests(&self) -> bool {
        !self.0.requests.borrow().is_empty()
    }

    pub fn set_free_slots(&self, count: usize) {
        self.0.free_slots.set(count);
    }

    fn can_open_window(&self) -> bool {
        self.0.free_slots.get() > self.0.requests.borrow().len()
    }

    /// Redraws every window, for a change that all of them show.
    pub(super) fn request_repaint(&self) {
        for window in self.0.windows.borrow().iter() {
            if let Some(ctx) = &window.ctx {
                ctx.request_repaint();
            }
        }
    }

    /// Leaves `tabs` for the first window that will still be there to take them, preferring
    /// `preferred`. Fails when there is no such window.
    fn deliver_tabs(
        &self,
        preferred: Option<u64>,
        tabs: Vec<TabEntry>,
    ) -> Result<(), Vec<TabEntry>> {
        let mut windows = self.0.windows.borrow_mut();
        let usable = |w: &WindowRecord| !w.closing;
        let target = windows
            .iter()
            .position(|w| usable(w) && Some(w.id) == preferred)
            .or_else(|| windows.iter().position(usable));
        let Some(window) = target.map(|i| &mut windows[i]) else {
            return Err(tabs);
        };
        window.tabs.extend(tabs);
        if let Some(ctx) = &window.ctx {
            ctx.request_repaint();
        }
        Ok(())
    }
}

/// Another window, as offered in a tab's menu.
pub(super) struct OtherWindow {
    pub(super) id: u64,
    pub(super) label: String,
}

/// A window's membership in the hub, which ends when the handle is dropped. eframe drops a
/// window's [`ContraApp`], and with it the handle, as soon as the window has closed.
pub struct WindowHandle {
    hub: WindowHub,
    id: u64,
}

impl WindowHandle {
    pub fn id(&self) -> u64 {
        self.id
    }

    pub(super) fn hub(&self) -> &WindowHub {
        &self.hub
    }

    pub(super) fn updates(&self) -> Rc<RefCell<UpdateManager>> {
        Rc::clone(&self.hub.0.updates)
    }

    fn with_record<R>(&self, f: impl FnOnce(&mut WindowRecord) -> R) -> R {
        let mut windows = self.hub.0.windows.borrow_mut();
        let record = windows
            .iter_mut()
            .find(|w| w.id == self.id)
            .expect("a window stays registered while its handle exists");
        f(record)
    }

    pub(super) fn attach(&self, ctx: egui::Context) {
        self.with_record(|w| w.ctx = Some(ctx));
    }

    /// Marks the window as about to close, so nothing is sent to it any more.
    pub(super) fn set_closing(&self) {
        self.with_record(|w| w.closing = true);
    }

    fn set_label(&self, label: String) {
        self.with_record(|w| w.label = label);
    }

    /// The other windows a tab can be moved to, oldest first.
    pub(super) fn others(&self) -> Vec<OtherWindow> {
        self.hub
            .0
            .windows
            .borrow()
            .iter()
            .filter(|w| w.id != self.id && !w.closing && w.ctx.is_some())
            .map(|w| OtherWindow {
                id: w.id,
                label: w.label.clone(),
            })
            .collect()
    }

    pub(super) fn has_others(&self) -> bool {
        !self.others().is_empty()
    }

    fn publish(&self, change: &SettingsChange) {
        for window in self.hub.0.windows.borrow_mut().iter_mut() {
            if window.id != self.id {
                window.settings.push(change.clone());
                if let Some(ctx) = &window.ctx {
                    ctx.request_repaint();
                }
            }
        }
    }
}

impl Drop for WindowHandle {
    fn drop(&mut self) {
        let record = {
            let mut windows = self.hub.0.windows.borrow_mut();
            let Some(idx) = windows.iter().position(|w| w.id == self.id) else {
                return;
            };
            windows.remove(idx)
        };
        // Tabs are still here if the window failed to open, or closed before taking them.
        if !record.tabs.is_empty() {
            let _ = self.hub.deliver_tabs(record.origin, record.tabs);
        }
        let next_ctx = self
            .hub
            .0
            .windows
            .borrow()
            .iter()
            .find_map(|w| w.ctx.clone());
        if let Some(ctx) = next_ctx {
            // An update check or update started from this window has to wake another one.
            self.hub.0.updates.borrow().notify_through(ctx);
        }
    }
}

/// The native window properties shared by every contra window. `size` is in points at a
/// zoom factor of 1.
pub fn window_viewport(
    title: String,
    size: [f32; 2],
    custom_titlebar: bool,
) -> egui::ViewportBuilder {
    let mut viewport = egui::ViewportBuilder::default()
        .with_app_id(crate::icon::APP_ID)
        .with_title(title)
        .with_inner_size(size)
        .with_min_inner_size(MIN_WINDOW_SIZE);
    if custom_titlebar {
        viewport = viewport.with_decorations(false);
    }
    if let Some(icon) = crate::icon::window_icon() {
        viewport = viewport.with_icon(icon);
    }
    viewport
}

/// Where the pointer ends up in a window opened by dropping a tab, relative to the window's
/// top-left corner. This puts the pointer on the new window's title bar or tab.
const DROP_OFFSET: egui::Vec2 = egui::vec2(60.0, 16.0);

/// What a window opened from another one takes over from it.
struct InheritedState {
    loaded: LoadedSettings,
    font_state: FontState,
    /// Whether the original window was still loading fonts, so `font_state` is incomplete.
    fonts_loading: bool,
    base_scale: f32,
    custom_titlebar: bool,
    alt_drag: bool,
}

impl ContraApp {
    /// Whether a tab can be moved out of this window into a new one.
    pub(super) fn can_detach_tab(&self) -> bool {
        self.tabs.len() > 1 && !self.allow_close && self.window.hub().can_open_window()
    }

    /// Moves a tab into a new window. `drop_pos` is where it was dropped, if it was
    /// dragged. Wayland does not let applications position windows and ignores it.
    pub(super) fn detach_tab(&mut self, ctx: &egui::Context, index: usize, drop_pos: Option<Pos2>) {
        if index >= self.tabs.len() || !self.can_detach_tab() {
            return;
        }
        let entry = self.take_tab(ctx, index);
        let mut viewport = window_viewport(
            entry.window_title.clone(),
            self.settings.window_size,
            self.custom_titlebar,
        );
        let inner_rect = ctx.input(|i| i.viewport().inner_rect);
        if let (Some(pos), Some(inner_rect)) = (drop_pos, inner_rect) {
            let on_screen = (inner_rect.min + pos.to_vec2() - DROP_OFFSET).to_vec2();
            // A window is created at a zoom factor of 1, before its app sets the zoom.
            viewport = viewport.with_position((on_screen * ctx.zoom_factor()).to_pos2());
        }

        let hub = self.window.hub().clone();
        let window = hub.add_window(Some(self.window.id()));
        let id = window.id();
        // The tab waits in the new window's inbox, so it comes back by itself if the
        // window cannot be opened.
        window.with_record(|w| w.tabs.push(entry));
        let inherited = InheritedState {
            loaded: LoadedSettings {
                settings: self.settings.clone(),
                load_failed: self.settings_read_only,
            },
            font_state: self.font_state.clone(),
            fonts_loading: self.startup_fonts_rx.is_some(),
            base_scale: self.base_scale,
            custom_titlebar: self.custom_titlebar,
            alt_drag: self.alt_drag.enabled,
        };
        hub.request_window(WindowRequest {
            id,
            viewport,
            create: Box::new(move |cc| Self::new_for_moved_tab(window, &cc.egui_ctx, inherited)),
        });
        ctx.request_repaint();
    }

    /// Creates the contents of a window opened by [`Self::detach_tab`]. It has no tabs until
    /// its first frame takes them from the inbox.
    fn new_for_moved_tab(
        window: WindowHandle,
        ctx: &egui::Context,
        inherited: InheritedState,
    ) -> Self {
        let mut prefetch = StartupPrefetch::empty();
        if inherited.fonts_loading {
            let families =
                FontSlot::ALL.map(|slot| inherited.loaded.settings.font_family(slot).clone());
            prefetch.fonts = spawn_startup_font_load(prefetch.notifier.clone(), families);
        }
        let mut app = Self::new_in_window(
            window,
            ctx,
            LaunchTarget::Empty,
            inherited.loaded,
            inherited.base_scale,
            prefetch,
        )
        .with_custom_titlebar(inherited.custom_titlebar)
        .with_alt_drag(inherited.alt_drag);
        app.tabs.clear();
        app.font_state = inherited.font_state;
        app.font_state.install(ctx);
        app
    }

    /// Moves a tab to another open window, closing this one if that was its last tab.
    pub(super) fn send_tab(&mut self, ctx: &egui::Context, index: usize, target: u64) {
        if index >= self.tabs.len() || !self.window.others().iter().any(|w| w.id == target) {
            return;
        }
        let entry = self.take_tab(ctx, index);
        if let Err(tabs) = self.window.hub().deliver_tabs(Some(target), vec![entry]) {
            self.tabs.extend(tabs);
        }
        if self.tabs.is_empty() {
            self.close_window(ctx);
        }
    }

    /// Removes a tab that is moving to another window.
    fn take_tab(&mut self, ctx: &egui::Context, index: usize) -> TabEntry {
        surrender_focus_and_popups(ctx);
        let entry = self.tabs.remove(index);
        if index < self.active || self.active >= self.tabs.len() {
            self.active = self.active.saturating_sub(1);
        }
        self.activate_current_tab(ctx);
        // The tab bar was already painted with this tab in it.
        ctx.request_repaint();
        entry
    }

    /// Takes the tabs that other windows have moved here and shows the last one.
    pub(super) fn receive_tabs(&mut self, ctx: &egui::Context) {
        let tabs = self.window.with_record(|w| std::mem::take(&mut w.tabs));
        if tabs.is_empty() {
            return;
        }
        for entry in tabs {
            if let Some(notifier) = entry.kind.notifier() {
                notifier.attach(ctx.clone());
            }
            self.tabs.push(entry);
        }
        surrender_focus_and_popups(ctx);
        self.active = self.tabs.len() - 1;
        self.activate_current_tab(ctx);
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        ctx.request_repaint();
    }

    /// Applies settings changed in other windows, and returns whether there were any. The
    /// caller compares the settings before and after to update everything that uses them.
    pub(super) fn receive_settings(&mut self, ctx: &egui::Context) -> bool {
        let changes = self.window.with_record(|w| std::mem::take(&mut w.settings));
        if changes.is_empty() {
            return false;
        }
        let zoom_before = self.settings.ui_zoom;
        for change in &changes {
            // The window that made the change also saves it and tells the others.
            for settings in [
                &mut self.settings,
                &mut self.saved_settings,
                &mut self.shared_settings,
            ] {
                settings.merge_diff(&change.before, &change.after);
            }
            if let Some(mode) = change.whitespace_for_open_tabs {
                self.set_whitespace_mode_of_open_tabs(mode);
            }
        }
        if self.settings.ui_zoom.to_bits() != zoom_before.to_bits() {
            let zoom = sanitize_ui_zoom(self.settings.ui_zoom);
            ctx.set_zoom_factor(effective_zoom(self.base_scale, zoom));
        }
        true
    }

    /// Keeps a font that failed to load in this window from being treated as a change made
    /// here, which would undo the choice in the window it came from.
    pub(super) fn accept_font_differences(&mut self) {
        for slot in FontSlot::ALL {
            let current = self.settings.font_family(slot).clone();
            *self.shared_settings.font_family_mut(slot) = current.clone();
            *self.saved_settings.font_family_mut(slot) = current;
        }
    }

    /// Sends settings changed in this window to the others.
    pub(super) fn publish_settings(&mut self) {
        let mut after = self.settings.clone();
        // Every window has its own size.
        after.window_size = self.shared_settings.window_size;
        let whitespace_for_open_tabs = self.whitespace_for_open_tabs.take();
        if after == self.shared_settings && whitespace_for_open_tabs.is_none() {
            return;
        }
        let before = std::mem::replace(&mut self.shared_settings, after.clone());
        self.window.publish(&SettingsChange {
            before: Rc::new(before),
            after: Rc::new(after),
            whitespace_for_open_tabs,
        });
    }

    /// Updates the name under which other windows offer this one in their tab menus.
    pub(super) fn sync_window_label(&self) {
        let Some(entry) = self.tabs.get(self.active) else {
            return;
        };
        let title = entry.kind.title();
        self.window.set_label(match self.tabs.len() {
            1 => format!("\"{title}\""),
            n => format!("\"{title}\" ({n} tabs)"),
        });
    }
}

impl Tab {
    /// The notifier used by the tab's background workers, if it can have any.
    fn notifier(&self) -> Option<&crate::RepaintNotifier> {
        match self {
            Self::FileDiff(tab) => Some(&tab.notifier),
            Self::DirDiff(tab) => Some(&tab.notifier),
            Self::GitVcs(tab) => Some(&tab.notifier),
            Self::GitLog(tab) => Some(&tab.notifier),
            Self::RepoTop(tab) => Some(&tab.notifier),
            Self::Launcher(_) | Self::DeferredFileDiff(_) | Self::DeferredGitLog(_) => None,
        }
    }
}
