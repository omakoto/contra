use std::path::{Path, PathBuf};

use eframe::egui::{
    self, text::LayoutJob, Align, Button, Key, Layout, RichText, ScrollArea, TextEdit, TextFormat,
    TextStyle, Ui,
};

use super::launch::{abbreviate_home_path, home_dir};
use super::LaunchTarget;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LauncherMode {
    TwoWayFile,
    ThreeWayFile,
    TwoWayDir,
    GitRepo,
    Markdown,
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

pub(super) fn show_launcher(
    ui: &mut Ui,
    state: &mut LauncherState,
    recent_dirs: &mut Vec<String>,
    allow_enter: bool,
) -> Option<LaunchTarget> {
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
                    mode_clicked |= ui
                        .selectable_value(&mut state.mode, LauncherMode::Markdown, "Markdown")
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
                    LauncherMode::Markdown => {
                        input_ids.push(path_row(ui, "Markdown file:", &mut state.path_a));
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
                let submit_label = if state.mode == LauncherMode::Markdown {
                    "Open"
                } else {
                    "Compare"
                };
                let submit = ui.button(submit_label).clicked()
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
                        LauncherMode::Markdown => {
                            LaunchTarget::markdown_for_file(trimmed(&state.path_a))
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

                if !recent_dirs.is_empty() {
                    if let Some(recent_target) =
                        show_recent_git_repo_dirs(ui, recent_dirs, &mut state.error)
                    {
                        if launch.is_none() {
                            launch = Some(recent_target);
                        }
                    }
                }
            });
            ui.add_space(16.0);
        });
    launch
}

fn show_recent_git_repo_dirs(
    ui: &mut Ui,
    recent_dirs: &mut Vec<String>,
    error: &mut Option<String>,
) -> Option<LaunchTarget> {
    let mut clicked_dir: Option<String> = None;
    let mut remove_idx: Option<usize> = None;
    let home = home_dir();

    ui.add_space(18.0);
    ui.separator();
    ui.add_space(8.0);
    ui.with_layout(Layout::top_down(Align::Min), |ui| {
        ui.label(RichText::new("Recent Git / Repo Directories").strong());
        ui.add_space(6.0);
        let row_height = (ui.text_style_height(&TextStyle::Button)
            + ui.spacing().button_padding.y * 2.0)
            .max(ui.spacing().interact_size.y);
        let remove_width = row_height.max(22.0);
        let item_spacing = ui.spacing().item_spacing.x;
        let button_font = TextStyle::Button.resolve(ui.style());
        let primary_color = ui.visuals().strong_text_color();
        let secondary_color = ui.visuals().weak_text_color();

        for (idx, dir) in recent_dirs.iter().enumerate() {
            ui.push_id(dir, |ui| {
                // Lay out left-to-right so keyboard Tab reaches the open button
                // before the destructive remove button.
                ui.allocate_ui_with_layout(
                    egui::vec2(ui.available_width(), row_height),
                    Layout::left_to_right(Align::Center),
                    |ui| {
                        let entry_width =
                            (ui.available_width() - remove_width - item_spacing).max(0.0);
                        let job = build_recent_dir_label(
                            dir,
                            home.as_deref(),
                            &button_font,
                            primary_color,
                            secondary_color,
                        );
                        let open_resp = ui
                            .allocate_ui_with_layout(
                                egui::vec2(entry_width, row_height),
                                Layout::top_down_justified(Align::Min),
                                |ui| {
                                    ui.add(Button::selectable(false, job).truncate())
                                        .on_hover_text(dir)
                                },
                            )
                            .inner;
                        if open_resp.clicked() {
                            clicked_dir = Some(dir.clone());
                        }

                        let remove_resp = ui
                            .add(
                                Button::new(RichText::new("×").color(secondary_color))
                                    .frame(false)
                                    .min_size(egui::vec2(remove_width, row_height)),
                            )
                            .on_hover_text("Remove from recent list");
                        if remove_resp.clicked() {
                            remove_idx = Some(idx);
                        }
                    },
                );
            });
        }
    });

    if let Some(idx) = remove_idx {
        recent_dirs.remove(idx);
    }
    if let Some(dir) = clicked_dir {
        match LaunchTarget::git_or_repo_for_dir(Path::new(&dir), false) {
            Ok(target) => {
                // If the stored entry was a symlink or unnormalized path whose
                // resolved root differs lexically, drop the old spelling so the
                // canonical root replaces it instead of duplicating the entry.
                let resolved_top = match &target {
                    LaunchTarget::GitLog { repo_root, .. } => Some(repo_root.as_path()),
                    LaunchTarget::RepoTop { repo_top } => Some(repo_top.as_path()),
                    _ => None,
                };
                if let Some(resolved_top) = resolved_top {
                    let norm = crate::git_vcs::normalize_canonical_path(crate::normalize_path(
                        resolved_top,
                        None,
                    ));
                    if norm.to_str().is_some_and(|s| s != dir.as_str()) {
                        recent_dirs.retain(|existing| existing != &dir);
                    }
                }
                *error = None;
                return Some(target);
            }
            Err(err) => {
                *error = Some(err);
                // The error label was already rendered above this section on the
                // current frame, so request a repaint to show it immediately.
                ui.ctx().request_repaint();
            }
        }
    }
    None
}

fn sanitize_single_line(text: &str) -> String {
    text.replace(['\r', '\n'], " ")
}

pub(super) fn build_recent_dir_label(
    raw_dir: &str,
    home: Option<&Path>,
    font_id: &egui::FontId,
    primary_color: egui::Color32,
    secondary_color: egui::Color32,
) -> LayoutJob {
    let path = Path::new(raw_dir);
    let display_path = sanitize_single_line(&abbreviate_home_path(path, home));
    let name = path
        .file_name()
        .map(|n| sanitize_single_line(&n.to_string_lossy()))
        .filter(|n| !n.is_empty());

    let mut job = LayoutJob::default();
    match name {
        Some(name) if name != display_path => {
            job.append(
                &name,
                0.0,
                TextFormat {
                    font_id: font_id.clone(),
                    color: primary_color,
                    ..Default::default()
                },
            );
            job.append(
                &format!("  {display_path}"),
                0.0,
                TextFormat {
                    font_id: font_id.clone(),
                    color: secondary_color,
                    ..Default::default()
                },
            );
        }
        _ => {
            job.append(
                &display_path,
                0.0,
                TextFormat {
                    font_id: font_id.clone(),
                    color: primary_color,
                    ..Default::default()
                },
            );
        }
    }
    job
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

