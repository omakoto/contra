//! Runs contra's windows on one winit event loop.
//!
//! `eframe::run_native` ties the whole process to a single main window. Here every window
//! is a complete eframe application of its own instead, so no window is special and any of
//! them can be closed first. [`Dispatcher`] owns those applications and passes winit's
//! events on to them.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Mutex;

use eframe::{EframeWinitApplication, UserEvent};
use winit::application::ApplicationHandler;
use winit::event::{DeviceEvent, DeviceId, StartCause, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::platform::run_on_demand::EventLoopExtRunOnDemand as _;
use winit::window::WindowId;

use crate::app::ContraApp;

/// Creates the contents of a window once its OpenGL context is ready.
pub type CreateApp = Box<dyn FnOnce(&eframe::CreationContext<'_>) -> ContraApp>;

/// Owned by a window's [`ContraApp`]. Dropping it tells the dispatcher that the window has
/// closed, because eframe drops the app at that point.
pub struct WindowGuard {
    closed: Rc<Cell<bool>>,
}

impl Drop for WindowGuard {
    fn drop(&mut self) {
        self.closed.set(true);
    }
}

/// Opens a window and runs the event loop until every window has closed.
pub fn run(app_id: &str, mut options: eframe::NativeOptions, create: CreateApp) -> Result<(), String> {
    capture_eframe_errors();
    let mut builder = EventLoop::<UserEvent>::with_user_event();
    if let Some(hook) = options.event_loop_builder.take() {
        hook(&mut builder);
    }
    let mut event_loop = builder
        .build()
        .map_err(|err| eframe::Error::from(err).to_string())?;

    let mut dispatcher = Dispatcher {
        windows: vec![AppWindow::new(app_id, options, create, &event_loop)],
        failed: false,
    };
    event_loop
        .run_app_on_demand(&mut dispatcher)
        .map_err(|err| eframe::Error::from(err).to_string())?;

    if dispatcher.failed {
        return Err(take_eframe_error().unwrap_or_else(|| "unknown eframe error".into()));
    }
    Ok(())
}

/// One window, together with the eframe application that owns it.
struct AppWindow {
    app: EframeWinitApplication<'static>,
    closed: Rc<Cell<bool>>,
    /// When this application wants to be woken up next. eframe assumes it is alone and
    /// overwrites the event loop's value, so each application's value is kept here.
    control_flow: ControlFlow,
}

impl AppWindow {
    fn new(
        app_id: &str,
        options: eframe::NativeOptions,
        create: CreateApp,
        event_loop: &EventLoop<UserEvent>,
    ) -> Self {
        let closed = Rc::new(Cell::new(false));
        let guard = WindowGuard {
            closed: Rc::clone(&closed),
        };
        let app = eframe::create_native(
            app_id,
            options,
            Box::new(move |cc| Ok(Box::new(create(cc).with_window_guard(guard)))),
            event_loop,
        );
        Self {
            app,
            closed,
            control_flow: ControlFlow::Wait,
        }
    }
}

struct Dispatcher {
    windows: Vec<AppWindow>,
    /// Whether an application stopped the event loop because of an error.
    failed: bool,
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
                self.failed = true;
                return;
            }
        }
        self.windows.retain(|window| !window.closed.get());
        if self.windows.is_empty() {
            event_loop.exit();
        } else {
            event_loop.set_control_flow(earliest(self.windows.iter().map(|w| w.control_flow)));
        }
    }
}

impl ApplicationHandler<UserEvent> for Dispatcher {
    fn new_events(&mut self, event_loop: &ActiveEventLoop, cause: StartCause) {
        self.dispatch(event_loop, |app| app.new_events(event_loop, cause));
    }

    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        self.dispatch(event_loop, |app| app.resumed(event_loop));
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

    #[test]
    fn closing_a_window_drops_its_guard() {
        let closed = Rc::new(Cell::new(false));
        let guard = WindowGuard {
            closed: Rc::clone(&closed),
        };
        let ctx = eframe::egui::Context::default();
        let app = ContraApp::new(
            &ctx,
            crate::app::LaunchTarget::Empty,
            crate::settings::LoadedSettings {
                settings: Default::default(),
                load_failed: true,
            },
            1.0,
        )
        .with_window_guard(guard);
        assert!(!closed.get());
        drop(app);
        assert!(closed.get());
    }
}
