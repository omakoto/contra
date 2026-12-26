#[cfg(all(unix, not(target_os = "macos")))]
use std::env;
#[cfg(all(unix, not(target_os = "macos")))]
use std::io::Read as _;
#[cfg(all(unix, not(target_os = "macos")))]
use std::process::{Command, Stdio};
#[cfg(any(test, all(unix, not(target_os = "macos"))))]
use std::sync::mpsc;
#[cfg(all(unix, not(target_os = "macos")))]
use std::sync::Arc;
#[cfg(all(unix, not(target_os = "macos")))]
use std::thread;
#[cfg(any(test, all(unix, not(target_os = "macos"))))]
use std::time::Duration;
#[cfg(all(unix, not(target_os = "macos")))]
use std::time::Instant;

use raw_window_handle::{HasDisplayHandle as _, RawDisplayHandle};

#[cfg(all(unix, not(target_os = "macos")))]
use crate::git_vcs::LfsCancelToken;

#[cfg(all(unix, not(target_os = "macos")))]
const SCALE_DETECT_TIMEOUT: Duration = Duration::from_millis(500);
#[cfg(all(unix, not(target_os = "macos")))]
const SUBPROCESS_TIMEOUT: Duration = Duration::from_secs(1);
#[cfg(all(unix, not(target_os = "macos")))]
const SUBPROCESS_POLL_INTERVAL: Duration = Duration::from_millis(10);
#[cfg(all(unix, not(target_os = "macos")))]
const MAX_SCALE_STDOUT_BYTES: u64 = 1024;

/// Background GNOME Wayland text-scaling query started before `eframe::run_native()`
/// so the `gsettings` subprocess overlaps with window and OpenGL initialization.
/// Dropping the handle cancels any in-flight subprocess so no worker lingers past
/// startup or on non-Wayland sessions.
#[derive(Default)]
pub struct PrefetchedScale {
    #[cfg(all(unix, not(target_os = "macos")))]
    rx: Option<mpsc::Receiver<f32>>,
    #[cfg(all(unix, not(target_os = "macos")))]
    cancel: Option<Arc<LfsCancelToken>>,
}

#[cfg(all(unix, not(target_os = "macos")))]
impl Drop for PrefetchedScale {
    fn drop(&mut self) {
        if let Some(cancel) = &self.cancel {
            cancel.cancel();
        }
    }
}

/// Spawns the GNOME `text-scaling-factor` query on a background thread when the
/// session may run on Wayland under GNOME. On X11, non-GNOME desktops, or
/// non-Unix platforms, this is a no-op.
pub fn spawn_wayland_scale_prefetch(may_use_wayland: bool) -> PrefetchedScale {
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let has_wayland = ["WAYLAND_DISPLAY", "WAYLAND_SOCKET"].into_iter().any(|var| {
            env::var_os(var)
                .and_then(|v| v.into_string().ok())
                .is_some_and(|v| !v.is_empty())
        });
        if !may_use_wayland || !has_wayland {
            return PrefetchedScale::default();
        }
        spawn_gnome_scale_query_if_allowed()
    }
    #[cfg(not(all(unix, not(target_os = "macos"))))]
    {
        let _ = may_use_wayland;
        PrefetchedScale {}
    }
}

#[cfg(any(test, all(unix, not(target_os = "macos"))))]
const MIN_GNOME_TEXT_SCALE: f32 = 0.5;
#[cfg(any(test, all(unix, not(target_os = "macos"))))]
const MAX_GNOME_TEXT_SCALE: f32 = 3.0;

/// Returns the additional UI scale factor needed to honor GNOME's
/// `org.gnome.desktop.interface text-scaling-factor` on Wayland.
///
/// On X11 (including XWayland), `winit` already derives `scale_factor` from
/// `Xft/DPI` / `Xft.dpi`, which GNOME sets to `96 * monitor_scale * text_scaling_factor`.
/// On Wayland, `winit` only receives the compositor's output/fractional surface scale,
/// so `text-scaling-factor` must be layered on top via `egui`'s `zoom_factor`.
///
/// Waits at most `SCALE_DETECT_TIMEOUT` so a stalled `gsettings` or D-Bus portal
/// call cannot block startup indefinitely, falling back to `1.0` on timeout or error.
pub fn detect_base_scale(cc: &eframe::CreationContext<'_>, prefetched: PrefetchedScale) -> f32 {
    if !is_wayland_display(cc) {
        return 1.0;
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let query = if prefetched.rx.is_some() {
            prefetched
        } else {
            spawn_gnome_scale_query_if_allowed()
        };
        query
            .rx
            .as_ref()
            .map_or(1.0, |rx| recv_scale_bounded(rx, SCALE_DETECT_TIMEOUT))
    }
    #[cfg(not(all(unix, not(target_os = "macos"))))]
    {
        let _ = prefetched;
        1.0
    }
}

fn is_wayland_display(cc: &eframe::CreationContext<'_>) -> bool {
    matches!(
        cc.display_handle().map(|h| h.as_raw()),
        Ok(RawDisplayHandle::Wayland(_))
    )
}

#[cfg(any(test, all(unix, not(target_os = "macos"))))]
fn recv_scale_bounded(rx: &mpsc::Receiver<f32>, timeout: Duration) -> f32 {
    rx.recv_timeout(timeout).unwrap_or(1.0)
}

#[cfg(all(unix, not(target_os = "macos")))]
fn spawn_gnome_scale_query_if_allowed() -> PrefetchedScale {
    let xdg_current = env::var("XDG_CURRENT_DESKTOP").ok();
    let xdg_session = env::var("XDG_SESSION_DESKTOP").ok();
    if !desktop_allows_gnome_settings(xdg_current.as_deref(), xdg_session.as_deref()) {
        return PrefetchedScale::default();
    }
    spawn_scale_query(|cancel| {
        query_gsettings_text_scale(cancel).or_else(|| query_portal_text_scale(cancel))
    })
}

#[cfg(all(unix, not(target_os = "macos")))]
fn spawn_scale_query(
    query: impl FnOnce(&LfsCancelToken) -> Option<f32> + Send + 'static,
) -> PrefetchedScale {
    let (tx, rx) = mpsc::channel();
    let cancel = Arc::new(LfsCancelToken::new());
    let worker_cancel = Arc::clone(&cancel);
    if thread::Builder::new()
        .name("contra-dpi-detect".into())
        .spawn(move || {
            if let Some(scale) = query(&worker_cancel) {
                let _ = tx.send(scale);
            }
        })
        .is_ok()
    {
        PrefetchedScale {
            rx: Some(rx),
            cancel: Some(cancel),
        }
    } else {
        PrefetchedScale::default()
    }
}

/// Allows querying GNOME's GSettings when the active session identifies as GNOME
/// or when no desktop session environment variables are set, while avoiding stale
/// GNOME dconf values on explicitly non-GNOME desktops (such as KDE, Sway, or Hyprland).
#[cfg(any(test, all(unix, not(target_os = "macos"))))]
fn desktop_allows_gnome_settings(
    xdg_current_desktop: Option<&str>,
    xdg_session_desktop: Option<&str>,
) -> bool {
    let mut saw_any = false;
    for raw in [xdg_current_desktop, xdg_session_desktop]
        .into_iter()
        .flatten()
    {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        saw_any = true;
        if trimmed
            .split(':')
            .any(|part| part.to_ascii_lowercase().contains("gnome"))
        {
            return true;
        }
    }
    !saw_any
}

/// Runs `cmd` in an isolated process group, killing and reaping the whole group
/// if `cancel` fires or `timeout` elapses so stalled probes never linger.
#[cfg(all(unix, not(target_os = "macos")))]
fn run_command_stdout_bounded(
    mut cmd: Command,
    cancel: &LfsCancelToken,
    timeout: Duration,
) -> Option<String> {
    if cancel.is_cancelled() {
        return None;
    }
    crate::git_vcs::configure_isolated_process_group(&mut cmd);
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    if !cancel.register_pid(child.id()) {
        cancel.terminate_and_clear(&mut child);
        return None;
    }
    let started = Instant::now();
    let status = loop {
        if cancel.is_cancelled() || started.elapsed() >= timeout {
            cancel.terminate_and_clear(&mut child);
            return None;
        }
        match cancel.try_wait_and_clear(&mut child) {
            Ok(Some(status)) => break status,
            Ok(None) => {
                let remaining = timeout.saturating_sub(started.elapsed());
                thread::sleep(SUBPROCESS_POLL_INTERVAL.min(remaining));
            }
            Err(_) => {
                cancel.terminate_and_clear(&mut child);
                return None;
            }
        }
    };
    if !status.success() {
        return None;
    }
    let stdout = child.stdout.take()?;
    let mut buf = Vec::new();
    stdout
        .take(MAX_SCALE_STDOUT_BYTES)
        .read_to_end(&mut buf)
        .ok()?;
    String::from_utf8(buf).ok()
}

#[cfg(all(unix, not(target_os = "macos")))]
fn query_gsettings_text_scale(cancel: &LfsCancelToken) -> Option<f32> {
    let mut cmd = Command::new("gsettings");
    crate::clear_inherited_gl_fallback(&mut cmd);
    cmd.env("LC_ALL", "C")
        .args(["get", "org.gnome.desktop.interface", "text-scaling-factor"]);
    let stdout = run_command_stdout_bounded(cmd, cancel, SUBPROCESS_TIMEOUT)?;
    parse_gsettings_scale(&stdout)
}

#[cfg(all(unix, not(target_os = "macos")))]
fn query_portal_text_scale(cancel: &LfsCancelToken) -> Option<f32> {
    // Fallback for sandboxed/Flatpak sessions where `gsettings` cannot read host dconf.
    // Both `--timeout 1` and `run_command_stdout_bounded` bound waits so neither an
    // unresponsive portal nor a pre-call bus connect stall can hang startup.
    let mut cmd = Command::new("gdbus");
    crate::clear_inherited_gl_fallback(&mut cmd);
    cmd.env("LC_ALL", "C").args([
        "call",
        "--session",
        "--timeout",
        "1",
        "--dest",
        "org.freedesktop.portal.Desktop",
        "--object-path",
        "/org/freedesktop/portal/desktop",
        "--method",
        "org.freedesktop.portal.Settings.Read",
        "org.gnome.desktop.interface",
        "text-scaling-factor",
    ]);
    let stdout = run_command_stdout_bounded(cmd, cancel, SUBPROCESS_TIMEOUT)?;
    parse_gdbus_variant_scale(&stdout)
}

#[cfg(any(test, all(unix, not(target_os = "macos"))))]
fn sanitize_scale(value: f32) -> Option<f32> {
    if value.is_finite() && value > 0.0 {
        Some(value.clamp(MIN_GNOME_TEXT_SCALE, MAX_GNOME_TEXT_SCALE))
    } else {
        None
    }
}

#[cfg(any(test, all(unix, not(target_os = "macos"))))]
fn parse_gsettings_scale(raw: &str) -> Option<f32> {
    let value: f32 = raw.trim().parse().ok()?;
    sanitize_scale(value)
}

/// Parses `gdbus` GVariant output such as `(<<1.5>>,)` or `(<<double 1.5>>,)`.
#[cfg(any(test, all(unix, not(target_os = "macos"))))]
fn parse_gdbus_variant_scale(raw: &str) -> Option<f32> {
    let inner = raw
        .trim()
        .trim_matches(|ch| matches!(ch, '(' | ')' | ',' | '<' | '>' | ' ' | '\t' | '\r' | '\n'));
    let token = inner.split_whitespace().last()?;
    let value: f32 = token.parse().ok()?;
    sanitize_scale(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_gsettings_and_clamps_to_gnome_range() {
        assert_eq!(parse_gsettings_scale("1.5\n"), Some(1.5));
        assert_eq!(parse_gsettings_scale(" 1.0 "), Some(1.0));
        assert_eq!(parse_gsettings_scale("0.25"), Some(MIN_GNOME_TEXT_SCALE));
        assert_eq!(parse_gsettings_scale("5.0"), Some(MAX_GNOME_TEXT_SCALE));
        assert_eq!(parse_gsettings_scale("0.0"), None);
        assert_eq!(parse_gsettings_scale("-1.5"), None);
        assert_eq!(parse_gsettings_scale("NaN"), None);
        assert_eq!(parse_gsettings_scale("inf"), None);
        assert_eq!(parse_gsettings_scale("not-a-number"), None);
    }

    #[test]
    fn parses_gdbus_portal_variant_formats() {
        assert_eq!(parse_gdbus_variant_scale("(<<1.5>>,)\n"), Some(1.5));
        assert_eq!(parse_gdbus_variant_scale("(<<double 1.25>>,)"), Some(1.25));
        assert_eq!(parse_gdbus_variant_scale("(<@d 2.0>,)"), Some(2.0));
        assert_eq!(parse_gdbus_variant_scale("(<<0.0>>,)"), None);
        assert_eq!(parse_gdbus_variant_scale("()"), None);
    }

    #[test]
    fn desktop_filter_accepts_gnome_and_unset_but_rejects_other_desktops() {
        assert!(desktop_allows_gnome_settings(Some("GNOME"), Some("gnome")));
        assert!(desktop_allows_gnome_settings(Some("ubuntu:GNOME"), Some("ubuntu")));
        assert!(desktop_allows_gnome_settings(Some("Budgie:GNOME"), None));
        assert!(desktop_allows_gnome_settings(None, Some("gnome-wayland")));
        assert!(desktop_allows_gnome_settings(None, None));
        assert!(desktop_allows_gnome_settings(Some("  "), Some("")));

        assert!(!desktop_allows_gnome_settings(Some("KDE"), Some("plasma")));
        assert!(!desktop_allows_gnome_settings(Some("sway"), None));
        assert!(!desktop_allows_gnome_settings(Some("Hyprland"), Some("hyprland")));
    }

    #[test]
    fn recv_scale_bounded_handles_value_disconnect_and_timeout() {
        let (tx, rx) = mpsc::channel();
        tx.send(1.25).unwrap();
        assert_eq!(recv_scale_bounded(&rx, Duration::from_millis(200)), 1.25);

        let (tx, rx) = mpsc::channel::<f32>();
        drop(tx);
        assert_eq!(recv_scale_bounded(&rx, Duration::from_millis(200)), 1.0);

        let (_tx, rx) = mpsc::channel::<f32>();
        let started = std::time::Instant::now();
        assert_eq!(recv_scale_bounded(&rx, Duration::from_millis(40)), 1.0);
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn bounded_scale_query_cancels_on_drop_and_kills_timed_out_subprocess() {
        let (done_tx, done_rx) = mpsc::channel();
        let query = spawn_scale_query(move |cancel| {
            while !cancel.is_cancelled() {
                thread::sleep(Duration::from_millis(5));
            }
            let _ = done_tx.send(());
            None
        });
        let rx = query.rx.as_ref().expect("worker should spawn");
        assert_eq!(recv_scale_bounded(rx, Duration::from_millis(40)), 1.0);
        drop(query);
        done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("dropping PrefetchedScale should cancel the worker");

        let cancel = LfsCancelToken::new();
        let mut ok_cmd = Command::new("sh");
        ok_cmd.args(["-c", "printf '1.5\\n'"]);
        assert_eq!(
            run_command_stdout_bounded(ok_cmd, &cancel, Duration::from_secs(2)).as_deref(),
            Some("1.5\n")
        );

        let mut fail_cmd = Command::new("sh");
        fail_cmd.args(["-c", "exit 1"]);
        assert_eq!(
            run_command_stdout_bounded(fail_cmd, &cancel, Duration::from_secs(2)),
            None
        );

        let mut slow_cmd = Command::new("sh");
        slow_cmd.args(["-c", "sleep 10"]);
        let started = Instant::now();
        assert_eq!(
            run_command_stdout_bounded(slow_cmd, &cancel, Duration::from_millis(80)),
            None
        );
        assert!(started.elapsed() < Duration::from_secs(2));
    }
}
