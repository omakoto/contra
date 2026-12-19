use std::path::{Path, PathBuf};

use eframe::egui::{self, Key, RichText, ScrollArea, TextEdit, Ui};

use crate::git_vcs::find_repo_root;

use super::LaunchTarget;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LauncherMode {
    TwoWayFile,
    ThreeWayFile,
    TwoWayDir,
    GitRepo,
}

pub(super) struct LauncherState {

    pub(super) mode: LauncherMode,
    pub(super) path_a: String,
    pub(super) path_b: String,
    pub(super) path_c: String,
    pub(super) output: String,
    pub(super) error: Option<String>,
}

impl Default for LauncherState {
    fn default() -> Self {
        Self {
            mode: LauncherMode::TwoWayFile,
            path_a: String::new(),
            path_b: String::new(),
            path_c: String::new(),
            output: String::new(),
            error: None,
        }
    }
}

pub(super) fn show_launcher(ui: &mut Ui, state: &mut LauncherState, allow_enter: bool) -> Option<LaunchTarget> {
    let mut launch = None;
    ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.add_space(24.0);
            ui.vertical_centered(|ui| {
                ui.set_max_width(560.0);
                if crate::icon::show_app_icon(ui, 56.0).is_some() {
                    ui.add_space(10.0);
                }
                ui.heading("contra — New Comparison");
                ui.add_space(12.0);
                let mut mode_clicked = false;
                ui.horizontal(|ui| {
                    mode_clicked |= ui
                        .selectable_value(&mut state.mode, LauncherMode::TwoWayFile, "2-way File")
                        .clicked();
                    mode_clicked |= ui
                        .selectable_value(
                            &mut state.mode,
                            LauncherMode::ThreeWayFile,
                            "3-way File",
                        )
                        .clicked();
                    mode_clicked |= ui
                        .selectable_value(
                            &mut state.mode,
                            LauncherMode::TwoWayDir,
                            "Directory Diff",
                        )
                        .clicked();
                    mode_clicked |= ui
                        .selectable_value(&mut state.mode, LauncherMode::GitRepo, "Git Log")
                        .clicked();
                });
                ui.add_space(12.0);

                match state.mode {
                    LauncherMode::TwoWayFile => {
                        path_row(ui, "Left file:", &mut state.path_a);
                        path_row(ui, "Right file:", &mut state.path_b);
                    }
                    LauncherMode::ThreeWayFile => {
                        path_row(ui, "Left file:", &mut state.path_a);
                        path_row(ui, "Middle / Base:", &mut state.path_b);
                        path_row(ui, "Right file:", &mut state.path_c);
                        path_row(ui, "Output (optional):", &mut state.output);
                    }
                    LauncherMode::TwoWayDir => {
                        path_row(ui, "Left folder:", &mut state.path_a);
                        path_row(ui, "Right folder:", &mut state.path_b);
                    }
                    LauncherMode::GitRepo => {
                        path_row(ui, "Repo path:", &mut state.path_a);
                    }
                }

                ui.add_space(12.0);
                let submit = ui.button("Compare").clicked()
                    || (allow_enter && !mode_clicked && ui.input(|i| i.key_pressed(Key::Enter)));
                if submit {
                    let trimmed = |s: &str| PathBuf::from(s.trim());
                    let result = match state.mode {
                        LauncherMode::TwoWayFile => LaunchTarget::from_cli(
                            vec![trimmed(&state.path_a), trimmed(&state.path_b)],
                            vec![],
                            None,
                        ),
                        LauncherMode::ThreeWayFile => {
                            let out = (!state.output.trim().is_empty())
                                .then(|| trimmed(&state.output));
                            LaunchTarget::from_cli(
                                vec![
                                    trimmed(&state.path_a),
                                    trimmed(&state.path_b),
                                    trimmed(&state.path_c),
                                ],
                                vec![],
                                out,
                            )
                        }
                        LauncherMode::TwoWayDir => {
                            let l = trimmed(&state.path_a);
                            let r = trimmed(&state.path_b);
                            if !l.is_dir() || !r.is_dir() {
                                Err("Both paths must be existing directories.".into())
                            } else {
                                Ok(LaunchTarget::Dirs { left: l, right: r })
                            }
                        }
                        LauncherMode::GitRepo => {
                            if state.path_a.trim().is_empty() {
                                find_repo_root(Path::new(".")).map(|repo_root| {
                                    LaunchTarget::GitLog {
                                        repo_root,
                                        subdir: None,
                                    }
                                })
                            } else {
                                LaunchTarget::git_log_for_dir(&trimmed(&state.path_a))
                            }
                        }
                    };
                    match result {
                        Ok(target) => {
                            state.error = None;
                            launch = Some(target);
                        }
                        Err(err) => state.error = Some(err),
                    }
                }
                if let Some(err) = &state.error {
                    ui.add_space(8.0);
                    ui.colored_label(ui.visuals().error_fg_color, err);
                }
            });
            ui.add_space(16.0);
        });
    launch
}

fn path_row(ui: &mut Ui, label: &str, value: &mut String) {
    ui.horizontal(|ui| {
        ui.add_sized([120.0, 22.0], egui::Label::new(RichText::new(label)));
        ui.add(TextEdit::singleline(value).desired_width(420.0));
    });
    ui.add_space(4.0);
}

