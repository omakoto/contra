use eframe::egui::{self, Color32, Theme, Visuals};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThemeId {
    #[default]
    Dark,
    Light,
    OceanLight,
    SolarizedDark,
    SolarizedLight,
    EightiesDark,
    MochaDark,
    HighContrastDark,
}

impl ThemeId {
    pub const ALL: &'static [Self] = &[
        Self::Dark,
        Self::Light,
        Self::OceanLight,
        Self::SolarizedDark,
        Self::SolarizedLight,
        Self::EightiesDark,
        Self::MochaDark,
        Self::HighContrastDark,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Dark => "Dark",
            Self::Light => "Light",
            Self::OceanLight => "Ocean Light",
            Self::SolarizedDark => "Solarized Dark",
            Self::SolarizedLight => "Solarized Light",
            Self::EightiesDark => "Eighties Dark",
            Self::MochaDark => "Mocha Dark",
            Self::HighContrastDark => "High Contrast Dark",
        }
    }

    pub fn is_dark(self) -> bool {
        !matches!(self, Self::Light | Self::OceanLight | Self::SolarizedLight)
    }

    pub fn syntect_theme(self) -> &'static str {
        match self {
            Self::Dark | Self::HighContrastDark => "base16-ocean.dark",
            Self::Light => "InspiredGitHub",
            Self::OceanLight => "base16-ocean.light",
            Self::SolarizedDark => "Solarized (dark)",
            Self::SolarizedLight => "Solarized (light)",
            Self::EightiesDark => "base16-eighties.dark",
            Self::MochaDark => "base16-mocha.dark",
        }
    }

    pub fn apply_to_ctx(self, ctx: &egui::Context) {
        let palette = Palette::for_theme(self);
        let base = if self.is_dark() {
            Theme::Dark
        } else {
            Theme::Light
        };
        let mut visuals = if self.is_dark() {
            Visuals::dark()
        } else {
            Visuals::light()
        };
        visuals.panel_fill = palette.gutter_bg;
        visuals.window_fill = palette.gutter_bg;
        visuals.extreme_bg_color = palette.editor_bg;
        visuals.faint_bg_color = palette.link_map_bg;
        visuals.window_stroke = egui::Stroke::new(1.0_f32, palette.gutter_border);
        visuals.selection.bg_fill = palette.selection_bg;
        visuals.selection.stroke = egui::Stroke::new(1.0_f32, palette.editor_text);
        visuals.text_cursor.stroke.color = palette.cursor;
        visuals.error_fg_color = palette.status_error;
        visuals.hyperlink_color = palette.status_modified;
        visuals.widgets.noninteractive.bg_fill = palette.gutter_bg;
        visuals.widgets.noninteractive.weak_bg_fill = palette.gutter_bg;
        visuals.widgets.noninteractive.bg_stroke = egui::Stroke::new(1.0_f32, palette.gutter_border);
        visuals.widgets.noninteractive.fg_stroke = egui::Stroke::new(1.0_f32, palette.editor_text);
        visuals.widgets.inactive.bg_fill = palette.link_map_bg;
        visuals.widgets.inactive.weak_bg_fill = palette.link_map_bg;
        visuals.widgets.inactive.bg_stroke = egui::Stroke::new(1.0_f32, palette.gutter_border);
        visuals.widgets.inactive.fg_stroke = egui::Stroke::new(1.0_f32, palette.editor_text);
        visuals.widgets.hovered.bg_stroke = egui::Stroke::new(1.0_f32, palette.status_modified);
        visuals.widgets.hovered.fg_stroke = egui::Stroke::new(1.0_f32, palette.editor_text);
        visuals.widgets.active.bg_stroke = egui::Stroke::new(1.0_f32, palette.status_modified);
        visuals.widgets.active.fg_stroke = egui::Stroke::new(1.0_f32, palette.editor_text);
        ctx.set_visuals_of(base, visuals);
        ctx.set_theme(base);
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffColorStrength {
    #[default]
    Subtle,
    Medium,
    Strong,
}

impl DiffColorStrength {
    pub const ALL: &'static [Self] = &[Self::Subtle, Self::Medium, Self::Strong];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Subtle => "Subtle",
            Self::Medium => "Medium",
            Self::Strong => "Strong",
        }
    }

    pub const fn description(self) -> &'static str {
        match self {
            Self::Subtle => "Softer, lower-intensity diff highlight backgrounds (default)",
            Self::Medium => "Balanced, medium-intensity diff highlight backgrounds",
            Self::Strong => "Stronger, higher-intensity diff highlight backgrounds",
        }
    }

    fn scale_fill_alpha(self, alpha: u8) -> u8 {
        match self {
            Self::Subtle => scale_alpha(alpha, 55, 100),
            Self::Medium => alpha,
            Self::Strong => scale_alpha(alpha, 145, 100),
        }
    }

    fn scale_stroke_alpha(self, alpha: u8) -> u8 {
        match self {
            Self::Subtle => scale_alpha(alpha, 75, 100),
            Self::Medium => alpha,
            Self::Strong => scale_alpha(alpha, 125, 100),
        }
    }
}

fn scale_alpha(alpha: u8, num: u32, den: u32) -> u8 {
    ((alpha as u32 * num + den / 2) / den).clamp(1, 255) as u8
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChunkVisual {
    Insert,
    Delete,
    Replace,
    Conflict,
    Moved,
}

#[derive(Clone, Debug)]
pub struct Palette {
    pub id: ThemeId,
    pub diff_color_strength: DiffColorStrength,
    pub dark: bool,
    pub high_contrast: bool,
    pub editor_bg: Color32,
    pub editor_text: Color32,
    pub gutter_bg: Color32,
    pub gutter_text: Color32,
    pub gutter_border: Color32,
    pub link_map_bg: Color32,
    pub active_line_tint: Color32,
    pub selection_bg: Color32,
    pub search_match_bg: Color32,
    pub cursor: Color32,
    pub status_same: Color32,
    pub status_modified: Color32,
    pub status_added: Color32,
    pub status_deleted: Color32,
    pub status_conflict: Color32,
    pub status_error: Color32,
    pub muted: Color32,
    chunk_insert: (u8, u8, u8),
    chunk_delete: (u8, u8, u8),
    chunk_replace: (u8, u8, u8),
    chunk_conflict: (u8, u8, u8),
    chunk_moved: (u8, u8, u8),
}

impl Palette {
    pub fn for_theme(id: ThemeId) -> Self {
        match id {
            ThemeId::Dark => Self::dark(),
            ThemeId::Light => Self::light(),
            ThemeId::OceanLight => Self::ocean_light(),
            ThemeId::SolarizedDark => Self::solarized_dark(),
            ThemeId::SolarizedLight => Self::solarized_light(),
            ThemeId::EightiesDark => Self::eighties_dark(),
            ThemeId::MochaDark => Self::mocha_dark(),
            ThemeId::HighContrastDark => Self::high_contrast_dark(),
        }
    }

    pub fn with_diff_color_strength(mut self, strength: DiffColorStrength) -> Self {
        self.diff_color_strength = strength;
        self
    }

    pub fn dark() -> Self {
        Self {
            id: ThemeId::Dark,
            diff_color_strength: DiffColorStrength::default(),
            dark: true,
            high_contrast: false,
            editor_bg: Color32::from_rgb(28, 31, 36),
            editor_text: Color32::from_rgb(218, 224, 232),
            gutter_bg: Color32::from_rgb(23, 26, 31),
            gutter_text: Color32::from_rgb(112, 122, 138),
            gutter_border: Color32::from_rgb(52, 58, 68),
            link_map_bg: Color32::from_rgb(22, 24, 29),
            active_line_tint: translucent(255, 255, 255, 11),
            selection_bg: translucent(82, 139, 255, 92),
            search_match_bg: translucent(240, 192, 64, 96),
            cursor: Color32::from_rgb(235, 240, 248),
            status_same: Color32::from_rgb(138, 148, 162),
            status_modified: Color32::from_rgb(116, 178, 255),
            status_added: Color32::from_rgb(118, 214, 132),
            status_deleted: Color32::from_rgb(235, 130, 130),
            status_conflict: Color32::from_rgb(255, 118, 118),
            status_error: Color32::from_rgb(255, 178, 92),
            muted: Color32::from_rgb(130, 140, 155),
            chunk_insert: (72, 184, 96),
            chunk_delete: (196, 96, 96),
            chunk_replace: (76, 142, 232),
            chunk_conflict: (232, 76, 86),
            chunk_moved: (172, 112, 232),
        }
    }

    fn light() -> Self {
        Self {
            id: ThemeId::Light,
            diff_color_strength: DiffColorStrength::default(),
            dark: false,
            high_contrast: false,
            editor_bg: Color32::from_rgb(252, 252, 253),
            editor_text: Color32::from_rgb(32, 36, 42),
            gutter_bg: Color32::from_rgb(241, 243, 246),
            gutter_text: Color32::from_rgb(122, 130, 142),
            gutter_border: Color32::from_rgb(210, 214, 222),
            link_map_bg: Color32::from_rgb(237, 239, 243),
            active_line_tint: translucent(0, 0, 0, 10),
            selection_bg: translucent(64, 132, 244, 72),
            search_match_bg: translucent(245, 196, 48, 128),
            cursor: Color32::from_rgb(24, 28, 34),
            status_same: Color32::from_rgb(106, 114, 126),
            status_modified: Color32::from_rgb(26, 98, 196),
            status_added: Color32::from_rgb(32, 128, 52),
            status_deleted: Color32::from_rgb(184, 52, 52),
            status_conflict: Color32::from_rgb(196, 32, 32),
            status_error: Color32::from_rgb(176, 102, 16),
            muted: Color32::from_rgb(112, 120, 132),
            chunk_insert: (56, 180, 78),
            chunk_delete: (214, 94, 94),
            chunk_replace: (50, 134, 228),
            chunk_conflict: (228, 72, 80),
            chunk_moved: (146, 84, 212),
        }
    }

    fn ocean_light() -> Self {
        Self {
            id: ThemeId::OceanLight,
            editor_bg: Color32::from_rgb(239, 241, 245),
            editor_text: Color32::from_rgb(38, 45, 54),
            gutter_bg: Color32::from_rgb(223, 226, 233),
            gutter_text: Color32::from_rgb(76, 84, 96),
            gutter_border: Color32::from_rgb(176, 182, 194),
            link_map_bg: Color32::from_rgb(214, 218, 227),
            cursor: Color32::from_rgb(30, 35, 42),
            status_same: Color32::from_rgb(76, 84, 96),
            status_added: Color32::from_rgb(22, 108, 42),
            status_error: Color32::from_rgb(146, 78, 8),
            muted: Color32::from_rgb(76, 84, 96),
            ..Self::light()
        }
    }

    fn solarized_dark() -> Self {
        Self {
            id: ThemeId::SolarizedDark,
            editor_bg: Color32::from_rgb(0, 43, 54),
            editor_text: Color32::from_rgb(172, 188, 190),
            gutter_bg: Color32::from_rgb(7, 54, 66),
            gutter_text: Color32::from_rgb(126, 148, 154),
            gutter_border: Color32::from_rgb(36, 86, 98),
            link_map_bg: Color32::from_rgb(4, 48, 60),
            selection_bg: translucent(38, 139, 210, 88),
            search_match_bg: translucent(181, 137, 0, 96),
            cursor: Color32::from_rgb(212, 224, 224),
            status_same: Color32::from_rgb(138, 158, 164),
            status_modified: Color32::from_rgb(92, 174, 232),
            status_added: Color32::from_rgb(154, 178, 24),
            status_deleted: Color32::from_rgb(242, 108, 104),
            status_conflict: Color32::from_rgb(246, 114, 166),
            status_error: Color32::from_rgb(236, 132, 78),
            muted: Color32::from_rgb(126, 148, 154),
            chunk_insert: (112, 136, 16),
            chunk_delete: (196, 56, 52),
            chunk_replace: (34, 122, 186),
            chunk_conflict: (184, 52, 116),
            chunk_moved: (144, 116, 220),
            ..Self::dark()
        }
    }

    fn solarized_light() -> Self {
        Self {
            id: ThemeId::SolarizedLight,
            editor_bg: Color32::from_rgb(253, 246, 227),
            editor_text: Color32::from_rgb(56, 72, 78),
            gutter_bg: Color32::from_rgb(238, 232, 213),
            gutter_text: Color32::from_rgb(90, 106, 112),
            gutter_border: Color32::from_rgb(194, 185, 164),
            link_map_bg: Color32::from_rgb(230, 223, 202),
            selection_bg: translucent(38, 139, 210, 68),
            search_match_bg: translucent(181, 137, 0, 88),
            cursor: Color32::from_rgb(40, 52, 56),
            status_same: Color32::from_rgb(86, 102, 108),
            status_modified: Color32::from_rgb(18, 96, 162),
            status_added: Color32::from_rgb(76, 98, 0),
            status_deleted: Color32::from_rgb(176, 34, 32),
            status_conflict: Color32::from_rgb(168, 24, 96),
            status_error: Color32::from_rgb(162, 56, 12),
            muted: Color32::from_rgb(86, 102, 108),
            chunk_insert: (146, 174, 48),
            chunk_delete: (224, 106, 102),
            chunk_replace: (96, 166, 222),
            chunk_conflict: (218, 108, 160),
            chunk_moved: (136, 112, 212),
            ..Self::light()
        }
    }

    fn eighties_dark() -> Self {
        Self {
            id: ThemeId::EightiesDark,
            editor_bg: Color32::from_rgb(45, 45, 45),
            editor_text: Color32::from_rgb(211, 208, 200),
            gutter_bg: Color32::from_rgb(36, 36, 36),
            gutter_text: Color32::from_rgb(122, 118, 114),
            gutter_border: Color32::from_rgb(68, 68, 68),
            link_map_bg: Color32::from_rgb(33, 33, 33),
            cursor: Color32::from_rgb(242, 240, 236),
            chunk_insert: (153, 204, 153),
            chunk_delete: (242, 119, 122),
            chunk_replace: (102, 153, 204),
            chunk_conflict: (249, 145, 87),
            chunk_moved: (204, 153, 204),
            ..Self::dark()
        }
    }

    fn mocha_dark() -> Self {
        Self {
            id: ThemeId::MochaDark,
            editor_bg: Color32::from_rgb(59, 50, 40),
            editor_text: Color32::from_rgb(208, 200, 198),
            gutter_bg: Color32::from_rgb(48, 40, 32),
            gutter_text: Color32::from_rgb(138, 124, 114),
            gutter_border: Color32::from_rgb(84, 71, 58),
            link_map_bg: Color32::from_rgb(44, 36, 29),
            cursor: Color32::from_rgb(245, 238, 235),
            muted: Color32::from_rgb(148, 134, 124),
            chunk_insert: (190, 181, 91),
            chunk_delete: (203, 96, 119),
            chunk_replace: (138, 179, 181),
            chunk_conflict: (210, 138, 113),
            chunk_moved: (176, 136, 208),
            ..Self::dark()
        }
    }

    fn high_contrast_dark() -> Self {
        Self {
            id: ThemeId::HighContrastDark,
            high_contrast: true,
            editor_bg: Color32::from_rgb(14, 16, 20),
            editor_text: Color32::from_rgb(245, 247, 250),
            gutter_bg: Color32::from_rgb(10, 12, 15),
            gutter_text: Color32::from_rgb(156, 166, 180),
            gutter_border: Color32::from_rgb(92, 102, 118),
            link_map_bg: Color32::from_rgb(8, 10, 13),
            active_line_tint: translucent(255, 255, 255, 18),
            selection_bg: translucent(96, 165, 255, 128),
            cursor: Color32::WHITE,
            chunk_insert: (56, 217, 102),
            chunk_delete: (244, 88, 88),
            chunk_replace: (74, 164, 255),
            chunk_conflict: (255, 68, 96),
            chunk_moved: (204, 116, 255),
            ..Self::dark()
        }
    }

    fn base_rgb(&self, kind: ChunkVisual) -> (u8, u8, u8) {
        match kind {
            ChunkVisual::Insert => self.chunk_insert,
            ChunkVisual::Delete => self.chunk_delete,
            ChunkVisual::Replace => self.chunk_replace,
            ChunkVisual::Conflict => self.chunk_conflict,
            ChunkVisual::Moved => self.chunk_moved,
        }
    }

    fn tint(&self, kind: ChunkVisual, alpha: u8) -> Color32 {
        let (r, g, b) = self.base_rgb(kind);
        if self.dark {
            translucent(r, g, b, alpha)
        } else {
            // Premultiply in gamma space on light surfaces so egui_glow's sRGB
            // `ONE, ONE_MINUS_SRC_ALPHA` blend composites cleanly as
            // `fg * a + bg * (1 - a)` without lifting RGB channels toward white.
            Color32::from_rgb(r, g, b).gamma_multiply_u8(alpha)
        }
    }

    pub fn line_bg(&self, kind: ChunkVisual, active: bool) -> Color32 {
        let alpha = match (self.dark, self.high_contrast, active) {
            (true, true, false) => 48,
            (true, true, true) => 76,
            (true, false, false) => 36,
            (true, false, true) => 60,
            (false, _, false) => 48,
            (false, _, true) => 80,
        };
        self.tint(kind, self.diff_color_strength.scale_fill_alpha(alpha))
    }

    pub fn inline_bg(&self, kind: ChunkVisual) -> Color32 {
        let alpha = if self.high_contrast {
            92
        } else if self.dark {
            76
        } else {
            96
        };
        self.tint(kind, self.diff_color_strength.scale_fill_alpha(alpha))
    }

    pub fn link_fill(&self, kind: ChunkVisual, active: bool) -> Color32 {
        let alpha = match (self.dark, self.high_contrast, active) {
            (true, true, false) => 88,
            (true, true, true) => 144,
            (true, false, false) => 62,
            (true, false, true) => 112,
            (false, _, false) => 84,
            (false, _, true) => 136,
        };
        self.tint(kind, self.diff_color_strength.scale_fill_alpha(alpha))
    }

    pub fn link_stroke(&self, kind: ChunkVisual, active: bool) -> Color32 {
        let alpha = if active || self.high_contrast { 240 } else { 145 };
        self.tint(kind, self.diff_color_strength.scale_stroke_alpha(alpha))
    }

    pub fn map_color(&self, kind: ChunkVisual) -> Color32 {
        let (r, g, b) = self.base_rgb(kind);
        Color32::from_rgb(r, g, b)
    }
}

/// Builds a semi-transparent color, applying `a` in linear light.
///
/// `Color32::from_rgba_unmultiplied` applies alpha to the gamma-encoded channels, which
/// makes low-alpha tints much fainter on dark surfaces. Contra's palettes and tint alphas
/// are tuned for linear light, so all translucent palette colors go through here.
pub fn translucent(r: u8, g: u8, b: u8, a: u8) -> Color32 {
    use egui::ecolor::{gamma_u8_from_linear_f32, linear_f32_from_gamma_u8, linear_f32_from_linear_u8};
    let alpha = linear_f32_from_linear_u8(a);
    let [r, g, b] = [r, g, b].map(|c| gamma_u8_from_linear_f32(linear_f32_from_gamma_u8(c) * alpha));
    Color32::from_rgba_premultiplied(r, g, b, a)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Simulates egui_glow's premultiplied gamma-space `ONE, ONE_MINUS_SRC_ALPHA` blend.
    fn composite_over(bg: Color32, fg: Color32) -> (u8, u8, u8) {
        let inv_a = 1.0 - (fg.a() as f32 / 255.0);
        let blend = |s: u8, d: u8| -> u8 { ((s as f32) + (d as f32) * inv_a).round().clamp(0.0, 255.0) as u8 };
        (blend(fg.r(), bg.r()), blend(fg.g(), bg.g()), blend(fg.b(), bg.b()))
    }

    fn channel_l1_distance(a: (u8, u8, u8), b: (u8, u8, u8)) -> u32 {
        a.0.abs_diff(b.0) as u32 + a.1.abs_diff(b.1) as u32 + a.2.abs_diff(b.2) as u32
    }

    #[test]
    fn dark_theme_diff_tints_and_selection_stay_visible() {
        let p = Palette::for_theme(ThemeId::Dark);
        let bg = (p.editor_bg.r(), p.editor_bg.g(), p.editor_bg.b());
        let distance = |fg| channel_l1_distance(bg, composite_over(p.editor_bg, fg));
        for kind in [
            ChunkVisual::Insert,
            ChunkVisual::Delete,
            ChunkVisual::Replace,
            ChunkVisual::Moved,
        ] {
            assert!(distance(p.line_bg(kind, false)) >= 60, "{kind:?} is too faint");
        }
        assert!(distance(p.selection_bg) >= 180, "selection is too faint");
        assert_eq!(translucent(10, 20, 30, 255), Color32::from_rgb(10, 20, 30));
        assert_eq!(translucent(10, 20, 30, 0), Color32::TRANSPARENT);
    }

    #[test]
    fn light_and_ocean_light_diff_tints_stay_visible_and_distinct() {
        for id in [ThemeId::Light, ThemeId::OceanLight] {
            for (strength, min_ir, min_del, min_hue_gap) in [
                (DiffColorStrength::Subtle, 30, 25, 5),
                (DiffColorStrength::Medium, 50, 40, 10),
            ] {
                let p = Palette::for_theme(id).with_diff_color_strength(strength);
                let bg = (p.editor_bg.r(), p.editor_bg.g(), p.editor_bg.b());
                let insert = composite_over(p.editor_bg, p.line_bg(ChunkVisual::Insert, false));
                let replace = composite_over(p.editor_bg, p.line_bg(ChunkVisual::Replace, false));
                let delete = composite_over(p.editor_bg, p.line_bg(ChunkVisual::Delete, false));
                let moved = composite_over(p.editor_bg, p.line_bg(ChunkVisual::Moved, false));

                assert!(
                    channel_l1_distance(bg, insert) >= min_ir,
                    "{id:?} {strength:?} insert too close to bg: {insert:?}"
                );
                assert!(
                    channel_l1_distance(bg, replace) >= min_ir,
                    "{id:?} {strength:?} replace too close to bg: {replace:?}"
                );
                assert!(
                    channel_l1_distance(bg, delete) >= min_del,
                    "{id:?} {strength:?} delete too close to bg: {delete:?}"
                );
                assert!(
                    channel_l1_distance(bg, moved) >= min_del,
                    "{id:?} {strength:?} moved too close to bg: {moved:?}"
                );
                // Insert stays distinctly green and replace stays distinctly blue rather than collapsing to pale cyan.
                assert!(
                    insert.1 > insert.2 + min_hue_gap,
                    "{id:?} {strength:?} insert lost green hue: {insert:?}"
                );
                assert!(
                    replace.2 > replace.1 + min_hue_gap,
                    "{id:?} {strength:?} replace lost blue hue: {replace:?}"
                );
                assert_ne!(insert, replace);
                assert_ne!(moved, insert);
                assert_ne!(moved, replace);
                assert_ne!(moved, delete);
            }
        }
    }

    #[test]
    fn light_theme_tints_stay_within_premultiplied_alpha_bounds() {
        for id in [ThemeId::Light, ThemeId::OceanLight, ThemeId::SolarizedLight] {
            for &strength in DiffColorStrength::ALL {
                let p = Palette::for_theme(id).with_diff_color_strength(strength);
                for kind in [
                    ChunkVisual::Insert,
                    ChunkVisual::Delete,
                    ChunkVisual::Replace,
                    ChunkVisual::Conflict,
                    ChunkVisual::Moved,
                ] {
                    let samples = [
                        p.line_bg(kind, false),
                        p.line_bg(kind, true),
                        p.inline_bg(kind),
                        p.link_fill(kind, false),
                        p.link_fill(kind, true),
                        p.link_stroke(kind, false),
                        p.link_stroke(kind, true),
                    ];
                    for c in samples {
                        // Premultiplied RGB channels <= alpha prevents gamma-space
                        // `ONE, ONE_MINUS_SRC_ALPHA` blending from clipping channels past 255.
                        assert!(
                            c.r() <= c.a() && c.g() <= c.a() && c.b() <= c.a(),
                            "{id:?} {strength:?} {kind:?} exceeds alpha bound: {c:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn diff_color_strength_scales_tint_alpha_monotonically() {
        for &id in ThemeId::ALL {
            let subtle = Palette::for_theme(id);
            assert_eq!(subtle.diff_color_strength, DiffColorStrength::Subtle);
            let medium = Palette::for_theme(id).with_diff_color_strength(DiffColorStrength::Medium);
            let strong = Palette::for_theme(id).with_diff_color_strength(DiffColorStrength::Strong);
            for kind in [
                ChunkVisual::Insert,
                ChunkVisual::Delete,
                ChunkVisual::Replace,
                ChunkVisual::Conflict,
                ChunkVisual::Moved,
            ] {
                assert!(subtle.line_bg(kind, false).a() < medium.line_bg(kind, false).a());
                assert!(medium.line_bg(kind, false).a() < strong.line_bg(kind, false).a());
                assert!(subtle.line_bg(kind, true).a() < medium.line_bg(kind, true).a());
                assert!(medium.line_bg(kind, true).a() < strong.line_bg(kind, true).a());
                assert!(subtle.inline_bg(kind).a() < medium.inline_bg(kind).a());
                assert!(medium.inline_bg(kind).a() < strong.inline_bg(kind).a());
                assert!(subtle.link_fill(kind, false).a() < medium.link_fill(kind, false).a());
                assert!(medium.link_fill(kind, false).a() < strong.link_fill(kind, false).a());
                assert!(subtle.link_fill(kind, true).a() < medium.link_fill(kind, true).a());
                assert!(medium.link_fill(kind, true).a() < strong.link_fill(kind, true).a());
                assert!(subtle.link_stroke(kind, false).a() < medium.link_stroke(kind, false).a());
                assert!(medium.link_stroke(kind, false).a() < strong.link_stroke(kind, false).a());
                assert!(subtle.link_stroke(kind, true).a() < medium.link_stroke(kind, true).a());
                assert!(medium.link_stroke(kind, true).a() < strong.link_stroke(kind, true).a());
            }
        }
    }
}
