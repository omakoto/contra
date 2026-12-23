# Wayland Startup Rendering Issues

## Brief Font Shift / Redraw on 2× HiDPI Displays

### Symptom

When `contra` starts on a 2× HiDPI Wayland display, text briefly renders slightly thicker/larger/softer for the first frame(s), then immediately redraws slightly smaller and sharper (a < 10% visual delta, while the window size stays the same).

### Root Cause

This is caused by Wayland's initial output-scale handoff in `winit` + `eframe`, not by asynchronous font loading:

1. **Unassigned initial output on Wayland**: A newly created `wl_surface` has no assigned `wl_output` until its first buffer is committed and mapped. Until then, `winit` reports `scale_factor = 1.0`.
2. **Frames 0–1 render at 1×**: `eframe` renders the initial frame(s) at `native_pixels_per_point = 1.0` (e.g. `pixels_per_point = 1.3` when `ui_zoom = 1.3`), and the Wayland compositor upscales that 1× buffer by 2× to fill the same physical area on the 2× display.
3. **Frame 2 switches to 2×**: Once mapped, the compositor delivers `wl_surface.enter` / `WindowEvent::ScaleFactorChanged(2.0)`, jumping `native_pixels_per_point` from `1.0` to `2.0` (`pixels_per_point = 2.6`) while the logical `screen_rect` stays unchanged.

Because the Wayland compositor already stretches the 1× buffer to the same physical dimensions on screen, the UI does not double in size. Instead, the small (< 10%) shift comes from:

- **1× upscaled blur → native 2× crisp strokes**: bilinearly upscaling 1×-rasterized glyphs makes strokes appear slightly thicker/larger; switching to native 2× rasterization makes them thinner and crisper.
- **`epaint` pixel rounding**: `egui`/`epaint` rounds glyph sizes (`round(size * ppp)`) and character advance widths to whole physical pixels, which quantizes slightly differently at `ppp = 1.3` (`~0.77 pt` steps) vs `ppp = 2.6` (`~0.38 pt` steps).

### Observed Startup Trace

Captured on `WAYLAND_DISPLAY=wayland-0` with default fonts (`font_family = null`) and `ui_zoom = 1.3`:

```text
frame=0 native_ppp=Some(1.0) zoom=1.300 ppp=1.300 screen=974.6x638.5 font_gen=1
frame=1 native_ppp=Some(1.0) zoom=1.300 ppp=1.300 screen=974.6x638.5 font_gen=1
frame=2 native_ppp=Some(2.0) zoom=1.300 ppp=2.600 screen=974.6x638.5 font_gen=1
```

### Potential Mitigations

- **Defer text on initial 1× Wayland frames**: Reuse the text-free startup loading chrome on Wayland while `native_pixels_per_point == 1.0` for the first few frames (with a short timeout fallback so true 1× displays are not held back). Panels and window chrome look identical at 1× and 2×, so text would appear directly at native 2× on Frame 2.
- **X11 / XWayland backend**: Running with `CONTRA_BACKEND=x11` (when `DISPLAY` is available) avoids this because `winit` knows the display scale synchronously before Frame 0.
