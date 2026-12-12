use std::path::PathBuf;
use std::sync::mpsc::{Receiver, TryRecvError};

use eframe::egui::{
    self, vec2, Align, Color32, Id, Key, Layout, Modifiers, RichText, ScrollArea, Sense, TextEdit,
    Ui,
};

use crate::external_editor::ExternalEditorConfig;
use crate::fonts::tree_font_metrics;
use crate::git_vcs::{spawn_status_scan, GitEntry, GitScanResult, GitStatusKind};
use crate::settings::GitVcsSettings;
use crate::theme::Palette;

pub struct GitOpenAction {
    pub repo_root: PathBuf,
    pub entry: GitEntry,
}

pub struct GitVcsTab {
    id: Id,
    title: String,
    repo_root: PathBuf,
    entries: Vec<GitEntry>,
    filtered_indices: Vec<usize>,
    error: Option<String>,
    status_message: Option<String>,
    elapsed_ms: f32,
    scan_rx: Option<Receiver<GitScanResult>>,
    show_modified: bool,
    show_added: bool,
    show_deleted: bool,
    show_conflicted: bool,
    query: String,
    selected: Option<usize>,
    scroll_y: f32,
    viewport_h: f32,
    last_row_stride: Option<f32>,
}

impl GitVcsTab {
    pub fn new(ctx: &egui::Context, id_seed: u64, repo_root: PathBuf, prefs: &GitVcsSettings) -> Self {
        let name = crate::path_display_name(&repo_root);
        let scan_rx = spawn_status_scan(ctx.clone(), repo_root.clone());
        Self {
            id: Id::new(("git_vcs_tab", id_seed)),
            title: format!("git: {name}"),
            repo_root,
            entries: Vec::new(),
            filtered_indices: Vec::new(),
            error: None,
            status_message: None,
            elapsed_ms: 0.0,
            scan_rx: Some(scan_rx),
            show_modified: prefs.show_modified,
            show_added: prefs.show_added,
            show_deleted: prefs.show_deleted,
            show_conflicted: prefs.show_conflicted,
            query: String::new(),
            selected: None,
            scroll_y: 0.0,
            viewport_h: 400.0,
            last_row_stride: None,
        }
    }

    pub fn title(&self) -> &str {
        &self.title
    }

    fn refresh(&mut self, ctx: &egui::Context) {
        self.status_message = None;
        self.scan_rx = Some(spawn_status_scan(ctx.clone(), self.repo_root.clone()));
    }

    fn open_selected_external(&mut self, external_editor: &ExternalEditorConfig) {
        let Some(&entry_idx) = self.selected.and_then(|i| self.filtered_indices.get(i)) else {
            return;
        };
        let entry = &self.entries[entry_idx];
        let path = self.repo_root.join(&entry.rel_path);
        if !path.exists() {
            self.status_message = Some(format!(
                "{} does not exist in the working tree.",
                entry.rel_path.display()
            ));
            return;
        }
        match external_editor.open_file(&path, 1) {
            Ok(()) => {
                self.status_message = Some(format!(
                    "Opened {} in external editor.",
                    entry.rel_path.display()
                ));
            }
            Err(err) => {
                self.status_message = Some(err);
            }
        }
    }

    fn step_change(&mut self, delta: i32, row_stride: f32) -> Option<f32> {
        let len = self.filtered_indices.len();
        if len == 0 {
            return None;
        }
        let target = match (self.selected, delta >= 0) {
            (Some(cur), true) => (cur + 1) % len,
            (Some(cur), false) => (cur + len - 1) % len,
            (None, true) => 0,
            (None, false) => len - 1,
        };
        self.selected = Some(target);
        crate::scroll_row_into_view(target, self.scroll_y, self.viewport_h, row_stride)
    }

    fn rebuild_filter(&mut self) {
        let q = self.query.trim().to_lowercase();
        self.filtered_indices = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| {
                let kind_ok = match e.kind {
                    GitStatusKind::Modified | GitStatusKind::Renamed | GitStatusKind::Other => {
                        self.show_modified
                    }
                    GitStatusKind::Added | GitStatusKind::Untracked => self.show_added,
                    GitStatusKind::Deleted => self.show_deleted,
                    GitStatusKind::Conflicted => self.show_conflicted,
                };
                kind_ok
                    && (q.is_empty() || e.display_path().to_lowercase().contains(&q))
            })
            .map(|(idx, _)| idx)
            .collect();
        self.selected = self.selected.filter(|&i| i < self.filtered_indices.len());
    }

    fn poll_scan(&mut self) {
        let Some(rx) = &self.scan_rx else {
            return;
        };
        match rx.try_recv() {
            Ok(result) => {
                self.scan_rx = None;
                self.elapsed_ms = result.elapsed_ms;
                match result.entries {
                    Ok(entries) => {
                        self.error = None;
                        self.entries = entries;
                        self.rebuild_filter();
                    }
                    Err(err) => {
                        self.error = Some(err);
                        self.entries.clear();
                        self.filtered_indices.clear();
                    }
                }
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                self.scan_rx = None;
                self.error = Some("Git status thread terminated unexpectedly.".into());
            }
        }
    }

    fn show_toolbar(&mut self, ui: &mut Ui, palette: &Palette) -> (bool, bool, bool) {
        let mut refresh = false;
        let mut refilter = false;
        let mut filter_focused = false;
        ui.horizontal_wrapped(|ui| {
            if self.scan_rx.is_some() {
                ui.spinner();
                ui.label(RichText::new("Running git status...").color(palette.muted));
            } else if ui
                .button("Refresh")
                .on_hover_text("Re-run git status to refresh changed files (Ctrl+R / F5)")
                .clicked()
            {
                refresh = true;
            }
            ui.separator();
            refilter |= ui
                .checkbox(&mut self.show_modified, "Modified")
                .on_hover_text("Show modified, renamed, and type-changed files")
                .changed();
            refilter |= ui
                .checkbox(&mut self.show_added, "Added / Untracked")
                .on_hover_text("Show staged new files and untracked files")
                .changed();
            refilter |= ui
                .checkbox(&mut self.show_deleted, "Deleted")
                .on_hover_text("Show deleted files")
                .changed();
            refilter |= ui
                .checkbox(&mut self.show_conflicted, "Conflicted")
                .on_hover_text("Show files with unresolved merge conflicts")
                .changed();
            let filter_resp = ui
                .add(
                    TextEdit::singleline(&mut self.query)
                        .desired_width(180.0)
                        .hint_text("Filter path..."),
                )
                .on_hover_text("Filter displayed files by path (case-insensitive substring)");
            filter_focused = filter_resp.has_focus();
            refilter |= filter_resp.changed();
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if self.scan_rx.is_none() && self.error.is_none() {
                    ui.label(
                        RichText::new(format!(
                            "{} / {} changed ({:.1} ms)",
                            self.filtered_indices.len(),
                            self.entries.len(),
                            self.elapsed_ms
                        ))
                        .color(palette.muted),
                    );
                }
                if let Some(msg) = &self.status_message {
                    ui.separator();
                    ui.label(RichText::new(msg).color(palette.status_modified));
                }
            });
        });
        (refresh, refilter, filter_focused)
    }

    fn prefs(&self) -> GitVcsSettings {
        GitVcsSettings {
            show_modified: self.show_modified,
            show_added: self.show_added,
            show_deleted: self.show_deleted,
            show_conflicted: self.show_conflicted,
        }
    }

    pub fn show(
        &mut self,
        ui: &mut Ui,
        prefs: &mut GitVcsSettings,
        palette: &Palette,
        tree_font_size: f32,
        external_editor: &ExternalEditorConfig,
        shortcuts_enabled: bool,
    ) -> Option<GitOpenAction> {
        self.poll_scan();
        let prefs_before = self.prefs();
        let (refresh, refilter, filter_focused) = self.show_toolbar(ui, palette);
        prefs.merge_diff(prefs_before, self.prefs());

        ui.label(
            RichText::new(self.repo_root.display().to_string())
                .small()
                .color(palette.muted),
        );
        ui.separator();

        let keys_active = ui.is_enabled() && shortcuts_enabled && !filter_focused;
        // Handle Escape before the error / empty-tree early returns so an in-flight
        // initial `git status` scan can be cancelled at any time.
        if keys_active && ui.input_mut(crate::escape_shortcut_pressed) {
            if self.scan_rx.take().is_some() {
                self.status_message = Some("Cancelled git status.".into());
            } else {
                self.status_message = None;
            }
        }

        if refresh || (shortcuts_enabled && crate::refresh_shortcut_pressed(ui)) {
            self.refresh(ui.ctx());
        } else if refilter {
            self.rebuild_filter();
        }

        if let Some(err) = &self.error {
            ui.colored_label(palette.status_error, err);
            return None;
        }
        if self.scan_rx.is_none() && self.entries.is_empty() {
            ui.label(RichText::new("Working tree is clean.").color(palette.muted));
            return None;
        }

        let mut open_action = None;
        let tree_font = tree_font_metrics(ui, tree_font_size);
        let row_h = tree_font.row_height;
        let item_spacing_y = ui.spacing().item_spacing.y;
        let row_stride = row_h + item_spacing_y;
        let rescaled_scroll_y = crate::rescale_list_scroll(
            &mut self.scroll_y,
            &mut self.last_row_stride,
            row_stride,
            item_spacing_y,
            self.filtered_indices.len(),
            self.viewport_h,
        );

        let mut change_scroll_y = None;
        if keys_active {
            #[derive(Clone, Copy)]
            enum VcsShortcut {
                StepChange(i32),
                OpenExternal,
            }
            const ALT: Modifiers = Modifiers::ALT;
            const CMD: Modifiers = Modifiers::COMMAND;
            const CMD_SHIFT: Modifiers = Modifiers::COMMAND.plus(Modifiers::SHIFT);
            const VCS_BINDINGS: &[(Modifiers, Key, VcsShortcut)] = &[
                (ALT, Key::ArrowUp, VcsShortcut::StepChange(-1)),
                (ALT, Key::ArrowDown, VcsShortcut::StepChange(1)),
                (CMD, Key::E, VcsShortcut::StepChange(-1)),
                (CMD, Key::D, VcsShortcut::StepChange(1)),
                (CMD_SHIFT, Key::O, VcsShortcut::OpenExternal),
            ];
            if let Some(action) = ui.input_mut(|i| crate::consume_exact_binding(i, VCS_BINDINGS)) {
                match action {
                    VcsShortcut::StepChange(delta) => {
                        change_scroll_y = self.step_change(delta, row_stride);
                    }
                    VcsShortcut::OpenExternal => self.open_selected_external(external_editor),
                }
            }
        }

        let pending_scroll_y = change_scroll_y
            .or_else(|| {
                crate::handle_list_keyboard_nav(
                    ui,
                    !keys_active,
                    &mut self.selected,
                    self.filtered_indices.len(),
                    self.scroll_y,
                    self.viewport_h,
                    row_stride,
                )
            })
            .or(rescaled_scroll_y);

        let mut scroll_area = ScrollArea::vertical()
            .id_salt(self.id.with("rows"))
            .auto_shrink([false, false]);
        if let Some(target_y) = pending_scroll_y {
            scroll_area = scroll_area.vertical_scroll_offset(target_y);
        }
        let scroll_out = scroll_area.show_rows(ui, row_h, self.filtered_indices.len(), |ui, range| {
                for row_pos in range {
                    let entry = &self.entries[self.filtered_indices[row_pos]];
                    let selected = self.selected == Some(row_pos);
                    let width = ui.available_width();
                    let (rect, resp) = ui.allocate_exact_size(vec2(width, row_h), Sense::click());
                    if selected {
                        ui.painter().rect_filled(rect, 0.0, palette.selection_bg);
                    } else if resp.hovered() {
                        ui.painter().rect_filled(rect, 0.0, palette.active_line_tint);
                    }
                    let color = kind_color(&entry.kind, palette);
                    let mut row_ui = ui.new_child(
                        egui::UiBuilder::new()
                            .max_rect(rect)
                            .layout(Layout::right_to_left(Align::Center)),
                    );
                    row_ui.add_space(8.0);
                    row_ui.label(
                        RichText::new(entry.kind.label())
                            .font(tree_font.secondary.clone())
                            .color(color),
                    );
                    row_ui.add_space(8.0);
                    row_ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        ui.add_space(8.0);
                        ui.label(
                            RichText::new(format!("{}{}", entry.index_code, entry.worktree_code))
                                .font(tree_font.mono.clone())
                                .strong()
                                .color(color),
                        );
                        ui.add_space(10.0);
                        ui.add(
                            egui::Label::new(
                                RichText::new(entry.display_path())
                                    .font(tree_font.primary.clone())
                                    .color(color),
                            )
                            .truncate(),
                        );
                    });

                    if resp.clicked() {
                        self.selected = Some(row_pos);
                    }
                    if resp.double_clicked() {
                        open_action = Some(GitOpenAction {
                            repo_root: self.repo_root.clone(),
                            entry: entry.clone(),
                        });
                    }
                }
            });
        self.scroll_y = scroll_out.state.offset.y.max(0.0);
        self.viewport_h = scroll_out.inner_rect.height().max(row_stride);

        if keys_active
            && ui.input(|i| !i.modifiers.command && !i.modifiers.alt && i.key_pressed(Key::Enter))
        {
            if let Some(&entry_idx) = self.selected.and_then(|i| self.filtered_indices.get(i)) {
                open_action = Some(GitOpenAction {
                    repo_root: self.repo_root.clone(),
                    entry: self.entries[entry_idx].clone(),
                });
            }
        }

        open_action
    }
}

fn kind_color(kind: &GitStatusKind, palette: &Palette) -> Color32 {
    match kind {
        GitStatusKind::Modified | GitStatusKind::Renamed | GitStatusKind::Other => {
            palette.status_modified
        }
        GitStatusKind::Added | GitStatusKind::Untracked => palette.status_added,
        GitStatusKind::Deleted => palette.status_deleted,
        GitStatusKind::Conflicted => palette.status_conflict,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn step_change_wraps_and_escape_cancels_scan_or_clears_status() {
        let ctx = egui::Context::default();
        crate::fonts::FontState::default().install(&ctx);
        let dir = tempfile::tempdir().unwrap();
        let mut tab = GitVcsTab::new(
            &ctx,
            1,
            dir.path().to_path_buf(),
            &GitVcsSettings::default(),
        );
        tab.scan_rx = None;
        tab.entries = vec![
            GitEntry {
                rel_path: "a.rs".into(),
                orig_path: None,
                index_code: ' ',
                worktree_code: 'M',
                kind: GitStatusKind::Modified,
            },
            GitEntry {
                rel_path: "b.rs".into(),
                orig_path: None,
                index_code: '?',
                worktree_code: '?',
                kind: GitStatusKind::Untracked,
            },
        ];
        tab.rebuild_filter();

        tab.step_change(1, 20.0);
        assert_eq!(tab.selected, Some(0));
        tab.step_change(1, 20.0);
        assert_eq!(tab.selected, Some(1));
        tab.step_change(1, 20.0);
        assert_eq!(tab.selected, Some(0));
        tab.step_change(-1, 20.0);
        assert_eq!(tab.selected, Some(1));

        let (_tx, rx) = mpsc::channel();
        tab.scan_rx = Some(rx);
        let mut prefs = GitVcsSettings::default();
        let palette = Palette::for_theme(crate::theme::ThemeId::Dark);
        let ext = ExternalEditorConfig {
            use_default_system_editor: true,
            command: String::new(),
        };
        let esc_input = || egui::RawInput {
            events: vec![egui::Event::Key {
                key: Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            }],
            ..Default::default()
        };
        let _ = ctx.run(esc_input(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                tab.show(ui, &mut prefs, &palette, 13.0, &ext, true);
            });
        });
        assert!(tab.scan_rx.is_none());
        assert!(tab.status_message.is_some());

        let _ = ctx.run(esc_input(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                tab.show(ui, &mut prefs, &palette, 13.0, &ext, true);
            });
        });
        assert!(tab.status_message.is_none());
    }
}
