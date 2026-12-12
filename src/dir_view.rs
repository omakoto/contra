use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::mpsc::TryRecvError;
use std::sync::Arc;

use eframe::egui::{
    self, vec2, Align, Button, Color32, Id, Key, Layout, RichText, ScrollArea, Sense, TextEdit, Ui,
};

use crate::dir_diff::{
    collect_changed_dir_paths, flatten_tree, populate_one_side_children, spawn_dir_scan,
    DirCompareOptions, DirCounts, DirFilter, DirNode, DirScanHandle, EntryStatus, FlatDirRow,
};
use crate::filters::{CompiledFileFilters, FileFilterRule};
use crate::fonts::{tree_arrow_width, tree_font_metrics};
use crate::settings::DirDiffSettings;
use crate::theme::Palette;

pub struct DirOpenAction {
    pub left: Option<PathBuf>,
    pub right: Option<PathBuf>,
    pub rel_path: PathBuf,
}

pub struct DirDiffTab {
    id: Id,
    title: String,
    left_root: PathBuf,
    right_root: PathBuf,
    options: DirCompareOptions,
    filter: DirFilter,
    nodes: Vec<DirNode>,
    counts: DirCounts,
    elapsed_ms: f32,
    expanded: HashSet<PathBuf>,
    flat_rows: Vec<FlatDirRow>,
    selected_row: Option<usize>,
    scroll_y: f32,
    viewport_h: f32,
    last_row_stride: Option<f32>,
    scan: Option<DirScanHandle>,
    scan_error: Option<String>,
    cancelled: bool,
}

impl DirDiffTab {
    pub fn new(
        ctx: &egui::Context,
        id_seed: u64,
        left_root: PathBuf,
        right_root: PathBuf,
        prefs: &DirDiffSettings,
        file_filters: &[FileFilterRule],
    ) -> Self {
        let ln = crate::path_display_name(&left_root);
        let rn = crate::path_display_name(&right_root);
        let options = DirCompareOptions {
            quick_stat: prefs.quick_stat,
            file_filters: Arc::new(CompiledFileFilters::compile(file_filters)),
        };
        let filter = DirFilter {
            show_same: prefs.show_same,
            show_modified: prefs.show_modified,
            show_left_only: prefs.show_left_only,
            show_right_only: prefs.show_right_only,
            query: String::new(),
        };
        let scan = spawn_dir_scan(
            ctx.clone(),
            left_root.clone(),
            right_root.clone(),
            options.clone(),
        );
        Self {
            id: Id::new(("dir_diff_tab", id_seed)),
            title: format!("{ln} <> {rn}"),
            left_root,
            right_root,
            options,
            filter,
            nodes: Vec::new(),
            counts: DirCounts::default(),
            elapsed_ms: 0.0,
            expanded: HashSet::new(),
            flat_rows: Vec::new(),
            selected_row: None,
            scroll_y: 0.0,
            viewport_h: 400.0,
            last_row_stride: None,
            scan: Some(scan),
            scan_error: None,
            cancelled: false,
        }
    }

    pub fn title(&self) -> &str {
        &self.title
    }

    pub fn set_file_filters(&mut self, ctx: &egui::Context, rules: &[FileFilterRule]) {
        self.options.file_filters = Arc::new(CompiledFileFilters::compile(rules));
        self.restart_scan(ctx);
    }

    fn restart_scan(&mut self, ctx: &egui::Context) {
        if let Some(prev) = self.scan.take() {
            prev.cancel.store(true, Ordering::Relaxed);
        }
        self.cancelled = false;
        self.scan = Some(spawn_dir_scan(
            ctx.clone(),
            self.left_root.clone(),
            self.right_root.clone(),
            self.options.clone(),
        ));
    }

    fn rebuild_flat(&mut self) {
        self.flat_rows = flatten_tree(&self.nodes, &self.expanded, &self.filter);
        self.selected_row = self.selected_row.filter(|&i| i < self.flat_rows.len());
    }

    fn poll_scan(&mut self, ctx: &egui::Context) {
        let Some(handle) = &self.scan else {
            return;
        };
        match handle.rx.try_recv() {
            Ok(result) => {
                self.scan = None;
                self.scan_error = None;
                self.nodes = result.nodes;
                self.counts = result.counts;
                self.elapsed_ms = result.elapsed_ms;
                self.cancelled = result.cancelled;
                self.expanded.clear();
                collect_changed_dir_paths(&self.nodes, &mut self.expanded);
                self.rebuild_flat();
            }
            Err(TryRecvError::Empty) => {
                ctx.request_repaint_after(std::time::Duration::from_millis(80));
            }
            Err(TryRecvError::Disconnected) => {
                self.scan = None;
                self.scan_error = Some("Directory scan thread terminated unexpectedly.".into());
            }
        }
    }

    fn show_toolbar(
        &mut self,
        ui: &mut Ui,
        palette: &Palette,
        file_filters: &mut [FileFilterRule],
    ) -> (bool, bool, bool, bool) {
        let mut rescan = false;
        let mut filters_changed = false;
        let mut refilter = false;
        let mut filter_focused = false;
        ui.horizontal_wrapped(|ui| {
            if let Some(handle) = &self.scan {
                if ui.button("Cancel").clicked() {
                    handle.cancel.store(true, Ordering::Relaxed);
                }
                ui.spinner();
                let count = handle.scanned.load(Ordering::Relaxed);
                ui.label(RichText::new(format!("Scanning ({count} entries)...")).color(palette.muted));
            } else if ui.button("Refresh").clicked() {
                rescan = true;
            }
            ui.separator();
            refilter |= ui.checkbox(&mut self.filter.show_modified, "Modified").changed();
            refilter |= ui.checkbox(&mut self.filter.show_left_only, "Left only").changed();
            refilter |= ui.checkbox(&mut self.filter.show_right_only, "Right only").changed();
            refilter |= ui.checkbox(&mut self.filter.show_same, "Same").changed();
            ui.separator();
            rescan |= ui
                .checkbox(&mut self.options.quick_stat, "Fast size+mtime")
                .on_hover_text("Skip byte comparison when regular file sizes and modification times match")
                .changed();
            let active_filters = file_filters.iter().filter(|r| r.active).count();
            let filter_label = if active_filters > 0 {
                format!("Filters ({active_filters})")
            } else {
                "Filters".into()
            };
            ui.menu_button(filter_label, |ui| {
                if file_filters.is_empty() {
                    ui.label(RichText::new("No file filters configured.").color(palette.muted));
                } else {
                    for rule in file_filters.iter_mut() {
                        let label = if !rule.name.trim().is_empty() {
                            rule.name.as_str()
                        } else if !rule.pattern.trim().is_empty() {
                            rule.pattern.as_str()
                        } else {
                            "(unnamed)"
                        };
                        if ui
                            .checkbox(&mut rule.active, label)
                            .on_hover_text(&rule.pattern)
                            .changed()
                        {
                            filters_changed = true;
                        }
                    }
                }
            });
            if ui.button("Expand changed").clicked() {
                collect_changed_dir_paths(&self.nodes, &mut self.expanded);
                refilter = true;
            }
            if ui.button("Collapse all").clicked() {
                self.expanded.clear();
                refilter = true;
            }
            let filter_resp = ui.add(
                TextEdit::singleline(&mut self.filter.query)
                    .desired_width(160.0)
                    .hint_text("Filter name..."),
            );
            filter_focused = filter_resp.has_focus();
            if filter_resp.changed() {
                refilter = true;
            }

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if self.scan.is_none() {
                    let prefix = if self.cancelled { "Cancelled: " } else { "" };
                    let err_part = if self.counts.errors > 0 {
                        format!(", {} err", self.counts.errors)
                    } else {
                        String::new()
                    };
                    let summary = format!(
                        "{prefix}{} mod, {} left, {} right, {} same{err_part} ({:.1} ms)",
                        self.counts.modified,
                        self.counts.left_only,
                        self.counts.right_only,
                        self.counts.same,
                        self.elapsed_ms
                    );
                    ui.label(RichText::new(summary).color(palette.muted));
                }
            });
        });
        (rescan, filters_changed, refilter, filter_focused)
    }

    fn prefs(&self) -> DirDiffSettings {
        DirDiffSettings {
            quick_stat: self.options.quick_stat,
            show_same: self.filter.show_same,
            show_modified: self.filter.show_modified,
            show_left_only: self.filter.show_left_only,
            show_right_only: self.filter.show_right_only,
        }
    }

    pub fn show(
        &mut self,
        ui: &mut Ui,
        prefs: &mut DirDiffSettings,
        file_filters: &mut [FileFilterRule],
        palette: &Palette,
        tree_font_size: f32,
        shortcuts_enabled: bool,
    ) -> Option<DirOpenAction> {
        self.poll_scan(ui.ctx());
        let prefs_before = self.prefs();
        let (rescan, filters_changed, refilter, filter_focused) =
            self.show_toolbar(ui, palette, file_filters);
        prefs.merge_diff(prefs_before, self.prefs());
        if let Some(err) = &self.scan_error {
            ui.colored_label(palette.status_error, err);
        }

        ui.horizontal(|ui| {
            ui.label(RichText::new(format!("L: {}", self.left_root.display())).small().color(palette.muted));
            ui.separator();
            ui.label(RichText::new(format!("R: {}", self.right_root.display())).small().color(palette.muted));
        });
        ui.separator();

        if ui.is_enabled() && shortcuts_enabled && !filter_focused {
            if let Some(handle) = &self.scan {
                if ui.input(|i| i.modifiers.is_none() && i.key_pressed(Key::Escape)) {
                    handle.cancel.store(true, Ordering::Relaxed);
                }
            }
        }
        if filters_changed {
            self.options.file_filters = Arc::new(CompiledFileFilters::compile(file_filters));
            self.restart_scan(ui.ctx());
        } else if rescan || (shortcuts_enabled && crate::refresh_shortcut_pressed(ui)) {
            self.restart_scan(ui.ctx());
        } else if refilter {
            self.rebuild_flat();
        }

        let mut toggle_dir: Option<PathBuf> = None;
        let mut open_action: Option<DirOpenAction> = None;
        let tree_font = tree_font_metrics(ui, tree_font_size);
        let arrow_w = tree_arrow_width(ui, &tree_font.primary);
        let row_h = tree_font.row_height;
        let item_spacing_y = ui.spacing().item_spacing.y;
        let row_stride = row_h + item_spacing_y;
        let rescaled_scroll_y = crate::rescale_list_scroll(
            &mut self.scroll_y,
            &mut self.last_row_stride,
            row_stride,
            item_spacing_y,
            self.flat_rows.len(),
            self.viewport_h,
        );

        let keys_active = ui.is_enabled() && shortcuts_enabled && !filter_focused;
        let pending_scroll_y = crate::handle_list_keyboard_nav(
            ui,
            !keys_active,
            &mut self.selected_row,
            self.flat_rows.len(),
            self.scroll_y,
            self.viewport_h,
            row_stride,
        )
        .or(rescaled_scroll_y);
        let no_mods = ui.input(|i| !i.modifiers.command && !i.modifiers.alt);
        if keys_active && no_mods {
            if let Some(row) = self.selected_row.and_then(|i| self.flat_rows.get(i)) {
                if row.is_dir
                    && ((ui.input(|i| i.key_pressed(Key::ArrowRight)) && !row.expanded)
                        || (ui.input(|i| i.key_pressed(Key::ArrowLeft)) && row.expanded))
                {
                    toggle_dir = Some(row.rel_path.clone());
                }
            }
        }

        let mut scroll_area = ScrollArea::vertical()
            .id_salt(self.id.with("rows"))
            .auto_shrink([false, false]);
        if let Some(target_y) = pending_scroll_y {
            scroll_area = scroll_area.vertical_scroll_offset(target_y);
        }
        let scroll_out = scroll_area.show_rows(ui, row_h, self.flat_rows.len(), |ui, range| {
                for idx in range {
                    let row = &self.flat_rows[idx];
                    let selected = self.selected_row == Some(idx);
                    let width = ui.available_width();
                    let (rect, resp) = ui.allocate_exact_size(vec2(width, row_h), Sense::click());
                    if selected {
                        ui.painter().rect_filled(rect, 0.0, palette.selection_bg);
                    } else if resp.hovered() {
                        ui.painter().rect_filled(rect, 0.0, palette.active_line_tint);
                    }
                    let color = status_color(&row.status, palette);
                    let indent = row.depth as f32 * arrow_w + 8.0;
                    let mut row_ui = ui.new_child(
                        egui::UiBuilder::new()
                            .max_rect(rect)
                            .layout(Layout::right_to_left(Align::Center)),
                    );
                    row_ui.add_space(8.0);
                    let status_text = match &row.status {
                        EntryStatus::Error(msg) => format!("Error: {msg}"),
                        other => other.label().to_owned(),
                    };
                    row_ui.label(
                        RichText::new(status_text)
                            .font(tree_font.secondary.clone())
                            .color(color),
                    );
                    row_ui.add_space(12.0);
                    row_ui.label(
                        RichText::new(format_size(row.right_size))
                            .font(tree_font.mono_small.clone())
                            .color(palette.muted),
                    );
                    row_ui.label(
                        RichText::new(format_size(row.left_size))
                            .font(tree_font.mono_small.clone())
                            .color(palette.muted),
                    );
                    row_ui.add_space(8.0);
                    row_ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        ui.add_space(indent);
                        if row.is_dir {
                            let arrow = if row.expanded { "v" } else { ">" };
                            if ui
                                .add_sized(
                                    [arrow_w, row_h],
                                    Button::new(
                                        RichText::new(arrow).font(tree_font.primary.clone()),
                                    )
                                    .frame(false),
                                )
                                .clicked()
                            {
                                toggle_dir = Some(row.rel_path.clone());
                            }
                            ui.add(
                                egui::Label::new(
                                    RichText::new(format!("{}/", row.name))
                                        .font(tree_font.primary.clone())
                                        .strong()
                                        .color(color),
                                )
                                .truncate(),
                            );
                        } else {
                            ui.allocate_space(vec2(arrow_w, row_h));
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&row.name)
                                        .font(tree_font.primary.clone())
                                        .color(color),
                                )
                                .truncate(),
                            );
                        }
                    });

                    if resp.clicked() {
                        self.selected_row = Some(idx);
                    }
                    if resp.double_clicked() {
                        if row.is_dir {
                            toggle_dir = Some(row.rel_path.clone());
                        } else {
                            open_action = self.action_for_row(row);
                        }
                    }
                }
            });
        self.scroll_y = scroll_out.state.offset.y.max(0.0);
        self.viewport_h = scroll_out.inner_rect.height().max(row_stride);

        if keys_active && no_mods && ui.input(|i| i.key_pressed(Key::Enter)) {
            if let Some(row) = self.selected_row.and_then(|i| self.flat_rows.get(i)) {
                if row.is_dir {
                    toggle_dir = Some(row.rel_path.clone());
                } else {
                    open_action = self.action_for_row(row);
                }
            }
        }

        if let Some(rel) = toggle_dir {
            if !self.expanded.remove(&rel) {
                populate_one_side_children(
                    &mut self.nodes,
                    &rel,
                    &self.left_root,
                    &self.right_root,
                    &self.options.file_filters,
                );
                self.expanded.insert(rel);
            }
            self.rebuild_flat();
        }

        open_action
    }

    fn action_for_row(&self, row: &FlatDirRow) -> Option<DirOpenAction> {
        let left = match row.status {
            EntryStatus::RightOnly => None,
            _ => Some(self.left_root.join(&row.rel_path)),
        };
        let right = match row.status {
            EntryStatus::LeftOnly => None,
            _ => Some(self.right_root.join(&row.rel_path)),
        };
        Some(DirOpenAction {
            left,
            right,
            rel_path: row.rel_path.clone(),
        })
    }
}

impl Drop for DirDiffTab {
    fn drop(&mut self) {
        if let Some(handle) = &self.scan {
            handle.cancel.store(true, Ordering::Relaxed);
        }
    }
}

fn status_color(status: &EntryStatus, palette: &Palette) -> Color32 {
    match status {
        EntryStatus::Same => palette.status_same,
        EntryStatus::Modified | EntryStatus::TypeMismatch => palette.status_modified,
        EntryStatus::LeftOnly => palette.status_deleted,
        EntryStatus::RightOnly => palette.status_added,
        EntryStatus::Error(_) => palette.status_error,
    }
}

fn format_size(size: Option<u64>) -> String {
    let Some(bytes) = size else {
        return format!("{:>9}", "-");
    };
    const UNITS: [&str; 4] = ["B", "KiB", "MiB", "GiB"];
    let mut val = bytes as f64;
    let mut unit = 0usize;
    while val >= 1024.0 && unit + 1 < UNITS.len() {
        val /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes:>7} B")
    } else {
        format!("{val:>5.1} {}", UNITS[unit])
    }
}
