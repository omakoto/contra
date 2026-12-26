use std::path::{Path, PathBuf};

use eframe::egui::{self, Key, RichText, ScrollArea, TextEdit, Ui};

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
                        .selectable_value(&mut state.mode, LauncherMode::GitRepo, "Git / Repo")
                        .clicked();
                });
                ui.add_space(12.0);

                let mut input_ids = Vec::with_capacity(4);
                match state.mode {
                    LauncherMode::TwoWayFile => {
                        input_ids.push(path_row(ui, "Left file:", &mut state.path_a));
                        input_ids.push(path_row(ui, "Right file:", &mut state.path_b));
                    }
                    LauncherMode::ThreeWayFile => {
                        input_ids.push(path_row(ui, "Left file:", &mut state.path_a));
                        input_ids.push(path_row(ui, "Middle / Base:", &mut state.path_b));
                        input_ids.push(path_row(ui, "Right file:", &mut state.path_c));
                        input_ids.push(path_row(ui, "Output (optional):", &mut state.output));
                    }
                    LauncherMode::TwoWayDir => {
                        input_ids.push(path_row(ui, "Left folder:", &mut state.path_a));
                        input_ids.push(path_row(ui, "Right folder:", &mut state.path_b));
                    }
                    LauncherMode::GitRepo => {
                        input_ids.push(path_row(ui, "Repo path:", &mut state.path_a));
                    }
                }

                ui.add_space(12.0);
                // Only submit on bare `Enter` when nothing outside the launcher's
                // path inputs holds focus so focused chrome buttons cannot also submit.
                let focus_allows_enter = ui
                    .ctx()
                    .memory(|m| m.focused())
                    .is_none_or(|id| input_ids.contains(&id));
                const ENTER: &[(egui::Modifiers, Key, ())] =
                    &[(egui::Modifiers::NONE, Key::Enter, ())];
                let submit = ui.button("Compare").clicked()
                    || (allow_enter
                        && !mode_clicked
                        && focus_allows_enter
                        && ui.input_mut(|i| crate::consume_exact_binding(i, ENTER).is_some()));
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
                                LaunchTarget::git_or_repo_for_dir(Path::new("."), false)
                            } else {
                                LaunchTarget::git_or_repo_for_dir(&trimmed(&state.path_a), true)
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

fn path_row(ui: &mut Ui, label: &str, value: &mut String) -> egui::Id {
    let resp = ui
        .horizontal(|ui| {
            ui.add_sized([120.0, 22.0], egui::Label::new(RichText::new(label)));
            ui.add(TextEdit::singleline(value).desired_width(420.0))
        })
        .inner;
    ui.add_space(4.0);
    resp.id
}

