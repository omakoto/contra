mod app;
mod diff_engine;
mod diff_view;
mod dir_diff;
mod dir_view;
mod editor_pane;
mod git_vcs;
mod settings;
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
        Box::new(move |cc| Ok(Box::new(MeldApp::new(&cc.egui_ctx, target, loaded_settings)))),
    ) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("meldrs: failed to start window: {err}");
            ExitCode::FAILURE
        }
    }
}
