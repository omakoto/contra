#[cfg(all(unix, not(target_os = "macos")))]
use std::env;
#[cfg(all(unix, not(target_os = "macos")))]
use std::process::Command;
#[cfg(all(unix, not(target_os = "macos")))]
use std::thread;

use raw_window_handle::{HasDisplayHandle as _, RawDisplayHandle};

/// Background GNOME Wayland text-scaling query started before `eframe::run_native()`
/// so the `gsettings` subprocess overlaps with window and OpenGL initialization.
pub struct PrefetchedScale {
    #[cfg(all(unix, not(target_os = "macos")))]
    handle: Option<thread::JoinHandle<Option<f32>>>,
}

impl Default for PrefetchedScale {
    fn default() -> Self {
        Self {
            #[cfg(all(unix, not(target_os = "macos")))]
            handle: None,
        }
    }
}

/// Spawns the GNOME `text-scaling-factor` query on a background thread when the
/// session may run on Wayland under GNOME. On X11, non-GNOME desktops, or
/// non-Unix platforms, this is a no-op.
pub fn spawn_wayland_scale_prefetch(may_use_wayland: bool) -> PrefetchedScale {
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if !may_use_wayland
            || !env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
        {
            return PrefetchedScale { handle: None };
        }
        let xdg_current = env::var("XDG_CURRENT_DESKTOP").ok();
        let xdg_session = env::var("XDG_SESSION_DESKTOP").ok();
        if !desktop_allows_gnome_settings(xdg_current.as_deref(), xdg_session.as_deref()) {
            return PrefetchedScale { handle: None };
        }
        let handle = thread::Builder::new()
            .name("contra-dpi-detect".into())
            .spawn(|| query_gsettings_text_scale().or_else(query_portal_text_scale))
            .ok();
        PrefetchedScale { handle }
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
pub fn detect_base_scale(cc: &eframe::CreationContext<'_>, prefetched: PrefetchedScale) -> f32 {
    if !is_wayland_display(cc) {
        return 1.0;
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    if let Some(handle) = prefetched.handle {
        return handle.join().ok().flatten().unwrap_or(1.0);
    }
    #[cfg(not(all(unix, not(target_os = "macos"))))]
    let _ = prefetched;
    detect_gnome_text_scaling_factor().unwrap_or(1.0)
}

fn is_wayland_display(cc: &eframe::CreationContext<'_>) -> bool {
    matches!(
        cc.display_handle().map(|h| h.as_raw()),
        Ok(RawDisplayHandle::Wayland(_))
    )
}

#[cfg(all(unix, not(target_os = "macos")))]
fn detect_gnome_text_scaling_factor() -> Option<f32> {
    let xdg_current = env::var("XDG_CURRENT_DESKTOP").ok();
    let xdg_session = env::var("XDG_SESSION_DESKTOP").ok();
    if !desktop_allows_gnome_settings(xdg_current.as_deref(), xdg_session.as_deref()) {
        return None;
    }
    query_gsettings_text_scale().or_else(query_portal_text_scale)
}

#[cfg(not(all(unix, not(target_os = "macos"))))]
fn detect_gnome_text_scaling_factor() -> Option<f32> {
    None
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

#[cfg(all(unix, not(target_os = "macos")))]
fn query_gsettings_text_scale() -> Option<f32> {
    let mut cmd = Command::new("gsettings");
    crate::clear_inherited_gl_fallback(&mut cmd);
    let output = cmd
        .env("LC_ALL", "C")
        .args(["get", "org.gnome.desktop.interface", "text-scaling-factor"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = std::str::from_utf8(&output.stdout).ok()?;
    parse_gsettings_scale(stdout)
}

#[cfg(all(unix, not(target_os = "macos")))]
fn query_portal_text_scale() -> Option<f32> {
    // Fallback for sandboxed/Flatpak sessions where `gsettings` cannot read host dconf.
    // `--timeout 1` bounds D-Bus waits so startup cannot stall on an unresponsive bus.
    let mut cmd = Command::new("gdbus");
    crate::clear_inherited_gl_fallback(&mut cmd);
    let output = cmd
        .env("LC_ALL", "C")
        .args([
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
        ])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = std::str::from_utf8(&output.stdout).ok()?;
    parse_gdbus_variant_scale(stdout)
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
}
