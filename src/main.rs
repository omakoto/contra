mod app;
mod diff_engine;
mod diff_view;
mod dir_diff;
mod dir_view;
mod dpi;
mod editor_pane;
mod external_editor;
mod filters;
mod fonts;
mod git_vcs;
mod settings;
mod settings_view;
mod syntax;
mod text_buf;
mod theme;
mod vcs_view;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::Parser;
use eframe::egui;

use crate::app::{LaunchTarget, MeldApp};
use crate::settings::{Settings, MIN_WINDOW_SIZE};

pub fn path_display_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

/// Consumes the first matching key-press event whose modifiers match `pattern`
/// exactly (unlike `InputState::consume_key`, which ignores extra Shift/Alt).
pub fn consume_exact_binding<T: Copy>(
    input: &mut egui::InputState,
    bindings: &[(egui::Modifiers, egui::Key, T)],
) -> Option<T> {
    for &(pattern, key, action) in bindings {
        let mut matched = false;
        input.events.retain(|event| {
            let hit = matches!(
                event,
                egui::Event::Key {
                    key: ev_key,
                    modifiers: ev_mods,
                    pressed: true,
                    ..
                } if *ev_key == key && ev_mods.matches_exact(pattern)
            );
            matched |= hit;
            !hit
        });
        if matched {
            return Some(action);
        }
    }
    None
}

/// Consumes a bare `Escape` key press (no modifiers) from `input`.
pub fn escape_shortcut_pressed(input: &mut egui::InputState) -> bool {
    const ESC: &[(egui::Modifiers, egui::Key, ())] = &[(egui::Modifiers::NONE, egui::Key::Escape, ())];
    consume_exact_binding(input, ESC).is_some()
}

/// Returns `true` and consumes the event when Meld's refresh shortcut (`Ctrl+R` / `F5`) is pressed.
pub fn refresh_shortcut_pressed(ui: &egui::Ui) -> bool {
    const BINDINGS: &[(egui::Modifiers, egui::Key, ())] = &[
        (egui::Modifiers::COMMAND, egui::Key::R, ()),
        (egui::Modifiers::NONE, egui::Key::F5, ()),
    ];
    ui.is_enabled() && ui.input_mut(|i| consume_exact_binding(i, BINDINGS).is_some())
}

/// Keeps the top visible row anchored when a virtualized list's row stride changes.
pub fn rescale_list_scroll(
    scroll_y: &mut f32,
    last_row_stride: &mut Option<f32>,
    row_stride: f32,
    item_spacing_y: f32,
    row_count: usize,
    viewport_h: f32,
) -> Option<f32> {
    let prev = last_row_stride.replace(row_stride)?;
    if (row_stride - prev).abs() <= 0.01 || prev <= 0.0 || *scroll_y <= 0.0 {
        return None;
    }
    let top_row = *scroll_y / prev;
    let total_h = (row_count as f32 * row_stride - item_spacing_y).max(0.0);
    let max_scroll = (total_h - viewport_h).max(0.0);
    let next_y = (top_row * row_stride).clamp(0.0, max_scroll);
    *scroll_y = next_y;
    Some(next_y)
}

/// Applies vertical keyboard navigation (`Up`/`Down`/`PageUp`/`PageDown`/`Home`/`End`)
/// to a single-select list while its filter input is unfocused, returning the
/// target scroll offset whenever the resulting selection lies outside the viewport.
pub fn handle_list_keyboard_nav(
    ui: &egui::Ui,
    filter_focused: bool,
    selected: &mut Option<usize>,
    len: usize,
    scroll_y: f32,
    viewport_h: f32,
    row_stride: f32,
) -> Option<f32> {
    if len == 0 || filter_focused || !ui.is_enabled() {
        return None;
    }
    let page = (viewport_h / row_stride).floor().max(1.0) as usize;
    let last = len - 1;
    let next = ui.input(|i| {
        if i.modifiers.command || i.modifiers.alt {
            return None;
        }
        if i.key_pressed(egui::Key::ArrowDown) {
            Some(selected.map_or(0, |cur| (cur + 1).min(last)))
        } else if i.key_pressed(egui::Key::ArrowUp) {
            Some(selected.map_or(last, |cur| cur.saturating_sub(1)))
        } else if i.key_pressed(egui::Key::PageDown) {
            Some(selected.map_or(page.min(last), |cur| (cur + page).min(last)))
        } else if i.key_pressed(egui::Key::PageUp) {
            Some(selected.map_or(0, |cur| cur.saturating_sub(page)))
        } else if i.key_pressed(egui::Key::Home) {
            Some(0)
        } else if i.key_pressed(egui::Key::End) {
            Some(last)
        } else {
            None
        }
    })?;
    *selected = Some(next);
    scroll_row_into_view(next, scroll_y, viewport_h, row_stride)
}

/// Returns the target vertical scroll offset needed to bring row `index` into
/// view, or `None` when it is already fully visible.
pub fn scroll_row_into_view(
    index: usize,
    scroll_y: f32,
    viewport_h: f32,
    row_stride: f32,
) -> Option<f32> {
    let top = index as f32 * row_stride;
    let bottom = top + row_stride;
    if top < scroll_y {
        Some(top)
    } else if bottom > scroll_y + viewport_h {
        Some((bottom - viewport_h).max(0.0))
    } else {
        None
    }
}

#[derive(Parser, Debug)]
#[command(name = "meldrs", version, about = "Fast Rust visual diff and merge tool")]
struct Cli {
    /// Custom pane label (repeatable, matched positionally to input paths).
    #[arg(short = 'L', long = "label", value_name = "LABEL")]
    labels: Vec<String>,

    /// Target file path when saving the merged result (middle pane for 3-way, right pane for 2-way).
    #[arg(short = 'o', long = "output", value_name = "OUTFILE")]
    output: Option<PathBuf>,

    /// Zero paths (launcher), 1 file/folder (Git diff/status), 2 files/folders, or 3 files.
    #[arg(value_name = "PATH")]
    paths: Vec<PathBuf>,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let target = match LaunchTarget::from_cli(cli.paths, cli.labels, cli.output) {
        Ok(target) => target,
        Err(err) => {
            eprintln!("meldrs: {err}");
            return ExitCode::from(2);
        }
    };

    let loaded_settings = Settings::load();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("meldrs")
            .with_inner_size(loaded_settings.settings.window_size)
            .with_min_inner_size(MIN_WINDOW_SIZE),
        ..Default::default()
    };

    match eframe::run_native(
        "meldrs",
        options,
        Box::new(move |cc| {
            let base_scale = dpi::detect_base_scale(cc);
            Ok(Box::new(MeldApp::new(
                &cc.egui_ctx,
                target,
                loaded_settings,
                base_scale,
            )))
        }),
    ) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("meldrs: failed to start window: {err}");
            ExitCode::FAILURE
        }
    }
}
