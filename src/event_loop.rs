//! Runs contra's windows on one winit event loop.
//!
//! `eframe::run_native` ties the whole process to a single main window. Here every window
//! is a complete eframe application of its own instead, so no window is special and any of
//! them can be closed first. [`Dispatcher`] owns those applications and passes winit's
//! events on to them.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Mutex;

use eframe::{EframeWinitApplication, UserEvent};
use winit::application::ApplicationHandler;
use winit::event::{DeviceEvent, DeviceId, StartCause, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::platform::run_on_demand::EventLoopExtRunOnDemand as _;
use winit::window::WindowId;

use crate::app::{WindowHub, WindowRequest};

/// How many windows can be opened during the lifetime of the process.
///
/// eframe applications can only be created before the event loop starts, so this many are
/// prepared in advance. They have no window or OpenGL context yet and cost almost nothing.
const MAX_WINDOWS: usize = 256;

/// Runs the event loop until every window has closed. `hub` must already hold the request
/// for the first window.
pub fn run(
    app_id: &str,
    event_loop_builder: Option<eframe::EventLoopBuilderHook>,
    hub: WindowHub,
) -> Result<(), String> {
    capture_eframe_errors();
    let mut builder = EventLoop::<UserEvent>::with_user_event();
    if let Some(hook) = event_loop_builder {
        hook(&mut builder);
    }
    let mut event_loop = builder
        .build()
        .map_err(|err| eframe::Error::from(err).to_string())?;

    let opening = Opening::default();
    let mut dispatcher = Dispatcher {
        spare: (0..MAX_WINDOWS)
            .map(|_| spare_app(app_id, &opening, &event_loop))
            .collect(),
        opening,
        hub,
        windows: Vec::new(),
        outcome: Outcome::Finished,
    };
    loop {
        event_loop
            .run_app_on_demand(&mut dispatcher)
            .map_err(|err| eframe::Error::from(err).to_string())?;
        match std::mem::replace(&mut dispatcher.outcome, Outcome::Finished) {
            Outcome::Finished => return Ok(()),
            Outcome::Failed => {
                return Err(take_eframe_error().unwrap_or_else(|| "unknown eframe error".into()));
            }
            // eframe has stopped the event loop, but the other windows are unaffected and
            // may have unsaved changes, so carry on with them.
            Outcome::WindowNotOpened => {
                let error = take_eframe_error().unwrap_or_default();
                eprintln!("contra: warning: failed to open a new window: {error}");
            }
        }
    }
}

/// The request for the window being opened right now, from which a spare application gets
/// its window properties and contents.
type Opening = Rc<RefCell<Option<WindowRequest>>>;

/// Creates an application that has no window until it receives its first `resumed` event.
fn spare_app(
    app_id: &str,
    opening: &Opening,
    event_loop: &EventLoop<UserEvent>,
) -> EframeWinitApplication<'static> {
    let for_viewport = Rc::clone(opening);
    let for_contents = Rc::clone(opening);
    let options = eframe::NativeOptions {
        window_builder: Some(Box::new(move |default| {
            let request = for_viewport.borrow();
            request.as_ref().map_or(default, |r| r.viewport.clone())
        })),
        ..Default::default()
    };
    eframe::create_native(
        app_id,
        options,
        Box::new(move |cc| {
            let request = for_contents.borrow_mut().take();
            let request = request.ok_or("no window was requested")?;
            Ok(Box::new((request.create)(cc)))
        }),
        event_loop,
    )
}

/// One window, together with the eframe application that owns it.
struct AppWindow {
    /// The window's id in the [`WindowHub`], which knows it for as long as it is open.
    id: u64,
    app: EframeWinitApplication<'static>,
    /// When this application wants to be woken up next. eframe assumes it is alone and
    /// overwrites the event loop's value, so each application's value is kept here.
    control_flow: ControlFlow,
}

/// Why the event loop has stopped.
enum Outcome {
    Finished,
    /// An open window, or the only one, had a fatal error.
    Failed,
    /// A further window could not be opened. The others are still there.
    WindowNotOpened,
}

struct Dispatcher {
    hub: WindowHub,
    spare: Vec<EframeWinitApplication<'static>>,
    opening: Opening,
    windows: Vec<AppWindow>,
    outcome: Outcome,
}

impl Dispatcher {
    /// Passes an event to every application. Each one ignores events for windows it does
    /// not own, and a repaint request does not say which application it is meant for.
    fn dispatch(
        &mut self,
        event_loop: &ActiveEventLoop,
        mut deliver: impl FnMut(&mut EframeWinitApplication<'static>),
    ) {
        if event_loop.exiting() {
            return;
        }
        for window in &mut self.windows {
            event_loop.set_control_flow(window.control_flow);
            deliver(&mut window.app);
            window.control_flow = event_loop.control_flow();
            // Only a fatal error makes an application stop the loop, because a closed one
            // is removed below before it can receive another event and do so.
            if event_loop.exiting() {
                self.outcome = Outcome::Failed;
                return;
            }
        }
        self.windows.retain(|window| self.hub.contains(window.id));
        if self.windows.is_empty() && !self.hub.has_requests() {
            event_loop.exit();
        }
        self.update_control_flow(event_loop);
    }

    fn update_control_flow(&self, event_loop: &ActiveEventLoop) {
        event_loop.set_control_flow(earliest(self.windows.iter().map(|w| w.control_flow)));
    }

    fn open_requested_windows(&mut self, event_loop: &ActiveEventLoop) {
        while !event_loop.exiting() {
            self.hub.set_free_slots(self.spare.len());
            let Some(request) = self.hub.take_request() else {
                break;
            };
            // Dropping a request gives its tab back to the window it came from.
            let Some(mut app) = self.spare.pop() else {
                continue;
            };
            let id = request.id;
            *self.opening.borrow_mut() = Some(request);
            event_loop.set_control_flow(ControlFlow::Wait);
            app.resumed(event_loop);
            let unopened = self.opening.borrow_mut().take();
            drop(unopened);
            if event_loop.exiting() {
                self.outcome = if self.windows.is_empty() {
                    Outcome::Failed
                } else {
                    Outcome::WindowNotOpened
                };
                return;
            }
            self.windows.push(AppWindow {
                id,
                app,
                control_flow: event_loop.control_flow(),
            });
        }
        self.update_control_flow(event_loop);
    }
}

impl ApplicationHandler<UserEvent> for Dispatcher {
    fn new_events(&mut self, event_loop: &ActiveEventLoop, cause: StartCause) {
        self.dispatch(event_loop, |app| app.new_events(event_loop, cause));
    }

    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        self.dispatch(event_loop, |app| app.resumed(event_loop));
        self.open_requested_windows(event_loop);
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UserEvent) {
        let UserEvent::RequestRepaint {
            viewport_id,
            when,
            cumulative_pass_nr,
        } = event;
        self.dispatch(event_loop, |app| {
            let event = UserEvent::RequestRepaint {
                viewport_id,
                when,
                cumulative_pass_nr,
            };
            app.user_event(event_loop, event);
        });
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        self.dispatch(event_loop, |app| app.window_event(event_loop, id, event.clone()));
    }

    fn device_event(&mut self, event_loop: &ActiveEventLoop, id: DeviceId, event: DeviceEvent) {
        self.dispatch(event_loop, |app| app.device_event(event_loop, id, event.clone()));
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        self.dispatch(event_loop, |app| app.about_to_wait(event_loop));
        self.open_requested_windows(event_loop);
    }

    fn suspended(&mut self, event_loop: &ActiveEventLoop) {
        self.dispatch(event_loop, |app| app.suspended(event_loop));
    }

    fn memory_warning(&mut self, event_loop: &ActiveEventLoop) {
        self.dispatch(event_loop, |app| app.memory_warning(event_loop));
    }

    /// Lets windows that are still open save their settings, such as when macOS quits the
    /// process with Cmd+Q.
    fn exiting(&mut self, event_loop: &ActiveEventLoop) {
        if matches!(self.outcome, Outcome::WindowNotOpened) {
            return;
        }
        for window in &mut self.windows {
            window.app.exiting(event_loop);
        }
    }
}

/// Combines the wake-up times of several applications, so that none of them is late.
fn earliest(flows: impl Iterator<Item = ControlFlow>) -> ControlFlow {
    flows.fold(ControlFlow::Wait, |acc, flow| match (acc, flow) {
        (ControlFlow::Poll, _) | (_, ControlFlow::Poll) => ControlFlow::Poll,
        (ControlFlow::Wait, other) | (other, ControlFlow::Wait) => other,
        (ControlFlow::WaitUntil(a), ControlFlow::WaitUntil(b)) => ControlFlow::WaitUntil(a.min(b)),
    })
}

/// Remembers the error that made an eframe application stop the event loop.
///
/// On an external event loop, eframe reports such an error only through the `log` crate.
struct EframeErrorLog {
    error: Mutex<Option<String>>,
}

const FATAL_ERROR_PREFIX: &str = "Exiting because of error: ";

static EFRAME_ERRORS: EframeErrorLog = EframeErrorLog {
    error: Mutex::new(None),
};

impl log::Log for EframeErrorLog {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.level() == log::Level::Error && metadata.target().starts_with("eframe")
    }

    fn log(&self, record: &log::Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }
        if let Some(error) = record.args().to_string().strip_prefix(FATAL_ERROR_PREFIX) {
            *self.error.lock().unwrap_or_else(|e| e.into_inner()) = Some(error.to_owned());
        }
    }

    fn flush(&self) {}
}

fn capture_eframe_errors() {
    if log::set_logger(&EFRAME_ERRORS).is_ok() {
        log::set_max_level(log::LevelFilter::Error);
    }
}

fn take_eframe_error() -> Option<String> {
    EFRAME_ERRORS
        .error
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn earliest_wake_up_of_all_windows_wins() {
        let soon = Instant::now();
        let later = soon + Duration::from_secs(1);
        let merge = |flows: &[ControlFlow]| earliest(flows.iter().copied());

        assert_eq!(merge(&[]), ControlFlow::Wait);
        assert_eq!(merge(&[ControlFlow::Wait, ControlFlow::Wait]), ControlFlow::Wait);
        for flows in [
            [ControlFlow::WaitUntil(later), ControlFlow::WaitUntil(soon)],
            [ControlFlow::WaitUntil(soon), ControlFlow::WaitUntil(later)],
            [ControlFlow::Wait, ControlFlow::WaitUntil(soon)],
            [ControlFlow::WaitUntil(soon), ControlFlow::Wait],
        ] {
            assert_eq!(merge(&flows), ControlFlow::WaitUntil(soon));
        }
        assert_eq!(
            merge(&[ControlFlow::WaitUntil(soon), ControlFlow::Poll, ControlFlow::Wait]),
            ControlFlow::Poll
        );
    }

    #[test]
    fn only_fatal_eframe_errors_are_captured() {
        let logger = EframeErrorLog {
            error: Mutex::new(None),
        };
        let send = |level, target, message: &str| {
            log::Log::log(
                &logger,
                &log::Record::builder()
                    .level(level)
                    .target(target)
                    .args(format_args!("{message}"))
                    .build(),
            );
            logger.error.lock().unwrap().take()
        };
        let fatal = "Exiting because of error: no display";
        assert_eq!(
            send(log::Level::Error, "eframe::native::run", fatal).as_deref(),
            Some("no display")
        );
        assert_eq!(send(log::Level::Error, "eframe::native::run", "Failed to save"), None);
        assert_eq!(send(log::Level::Error, "winit", fatal), None);
        assert_eq!(send(log::Level::Warn, "eframe::native::run", fatal), None);
    }
}
