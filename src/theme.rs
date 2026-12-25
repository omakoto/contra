use eframe::egui::epaint::AlphaFromCoverage;
use eframe::egui::{self, Color32, Theme, Visuals};
use serde::{Deserialize, Serialize};

pub const DEFAULT_TEXT_COLOR_GAMMA: f32 = 1.0;
pub const MIN_TEXT_COLOR_GAMMA: f32 = 0.4;
pub const MAX_TEXT_COLOR_GAMMA: f32 = 1.5;

pub const DEFAULT_LIGHT_FONT_COVERAGE_GAMMA: f32 = 1.0;
pub const DEFAULT_DARK_FONT_COVERAGE_GAMMA: f32 = 0.5;
pub const MIN_FONT_COVERAGE_GAMMA: f32 = 0.25;
pub const MAX_FONT_COVERAGE_GAMMA: f32 = 1.5;

pub const fn default_font_coverage_gamma(dark: bool) -> f32 {
    if dark {
        DEFAULT_DARK_FONT_COVERAGE_GAMMA
    } else {
        DEFAULT_LIGHT_FONT_COVERAGE_GAMMA
    }
}

pub fn sanitize_text_color_gamma(value: f32) -> f32 {
    if value.is_finite() && value > 0.0 {
        value.clamp(MIN_TEXT_COLOR_GAMMA, MAX_TEXT_COLOR_GAMMA)
    } else {
        DEFAULT_TEXT_COLOR_GAMMA
    }
}

pub fn sanitize_font_coverage_gamma(dark: bool, value: f32) -> f32 {
    if value.is_finite() && value > 0.0 {
        value.clamp(MIN_FONT_COVERAGE_GAMMA, MAX_FONT_COVERAGE_GAMMA)
    } else {
        default_font_coverage_gamma(dark)
    }
}

/// Applies standard display gamma `c^(1/gamma)` to a foreground/text color:
/// `< 1.0` darkens mid-tones, `> 1.0` brightens them, and `1.0` leaves the color unchanged.
pub fn apply_text_gamma(color: Color32, gamma: f32) -> Color32 {
    let gamma = sanitize_text_color_gamma(gamma);
    if (gamma - DEFAULT_TEXT_COLOR_GAMMA).abs() <= 1e-4 {
        return color;
    }
    let a = color.a();
    if a == 0 {
        return color;
    }
    let exp = 1.0 / gamma;
    let transform = |c: u8| -> u8 {
        if a == 255 {
            ((c as f32 / 255.0).powf(exp) * 255.0)
                .round()
                .clamp(0.0, 255.0) as u8
        } else {
            let alpha = a as f32;
            let unpremul = (c as f32 / alpha).clamp(0.0, 1.0);
            (unpremul.powf(exp) * alpha).round().clamp(0.0, alpha) as u8
        }
    };
    Color32::from_rgba_premultiplied(
        transform(color.r()),
        transform(color.g()),
        transform(color.b()),
        a,
    )
}

/// Maps a theme polarity and font coverage gamma slider value to egui's glyph
/// rasterization curve, preserving egui's exact built-in defaults at the default
/// slider positions (`Linear` for light themes, `TwoCoverageMinusCoverageSq` for dark).
pub fn font_alpha_from_coverage(dark: bool, gamma: f32) -> AlphaFromCoverage {
    let sanitized = sanitize_font_coverage_gamma(dark, gamma);
    let default_gamma = default_font_coverage_gamma(dark);
    if (sanitized - default_gamma).abs() <= 1e-4 {
        if dark {
            AlphaFromCoverage::DARK_MODE_DEFAULT
        } else {
            AlphaFromCoverage::LIGHT_MODE_DEFAULT
        }
    } else if (sanitized - 1.0).abs() <= 1e-4 {
        AlphaFromCoverage::Linear
    } else {
        AlphaFromCoverage::Gamma(sanitized)
    }
}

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

    #[cfg(test)]
    pub fn apply_to_ctx(self, ctx: &egui::Context) {
        self.apply_to_ctx_with_gamma(
            ctx,
            DEFAULT_TEXT_COLOR_GAMMA,
            default_font_coverage_gamma(self.is_dark()),
        );
    }

    pub fn apply_to_ctx_with_gamma(
        self,
        ctx: &egui::Context,
        text_color_gamma: f32,
        font_coverage_gamma: f32,
    ) {
        let base_palette = Palette::for_theme(self);
        let palette = base_palette.clone().with_text_color_gamma(text_color_gamma);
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
        visuals.text_alpha_from_coverage =
            font_alpha_from_coverage(self.is_dark(), font_coverage_gamma);
        visuals.panel_fill = base_palette.gutter_bg;
        visuals.window_fill = base_palette.gutter_bg;
        visuals.extreme_bg_color = base_palette.editor_bg;
        visuals.faint_bg_color = base_palette.link_map_bg;
        visuals.window_stroke = egui::Stroke::new(1.0_f32, base_palette.gutter_border);
        visuals.selection.bg_fill = base_palette.selection_bg;
        visuals.selection.stroke = egui::Stroke::new(1.0_f32, palette.editor_text);
        visuals.text_cursor.stroke.color = base_palette.cursor;
        visuals.error_fg_color = palette.status_error;
        visuals.warn_fg_color = apply_text_gamma(visuals.warn_fg_color, palette.text_color_gamma);
        visuals.hyperlink_color = palette.status_modified;
        visuals.widgets.noninteractive.bg_fill = base_palette.gutter_bg;
        visuals.widgets.noninteractive.weak_bg_fill = base_palette.gutter_bg;
        visuals.widgets.noninteractive.bg_stroke =
            egui::Stroke::new(1.0_f32, base_palette.gutter_border);
        visuals.widgets.noninteractive.fg_stroke =
            egui::Stroke::new(1.0_f32, palette.editor_text);
        visuals.widgets.inactive.bg_fill = base_palette.link_map_bg;
        visuals.widgets.inactive.weak_bg_fill = base_palette.link_map_bg;
        visuals.widgets.inactive.bg_stroke =
            egui::Stroke::new(1.0_f32, base_palette.gutter_border);
        visuals.widgets.inactive.fg_stroke = egui::Stroke::new(1.0_f32, palette.editor_text);
        visuals.widgets.hovered.bg_stroke =
            egui::Stroke::new(1.0_f32, base_palette.status_modified);
        visuals.widgets.hovered.fg_stroke = egui::Stroke::new(1.0_f32, palette.editor_text);
        visuals.widgets.active.bg_stroke =
            egui::Stroke::new(1.0_f32, base_palette.status_modified);
        visuals.widgets.active.fg_stroke = egui::Stroke::new(1.0_f32, palette.editor_text);
        visuals.widgets.open.fg_stroke = egui::Stroke::new(1.0_f32, palette.editor_text);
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
    pub text_color_gamma: f32,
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

    /// Recomputes all foreground/text colors from the base theme using `gamma`
    /// while leaving background, surface, border, and diff-tint colors untouched.
    pub fn with_text_color_gamma(mut self, gamma: f32) -> Self {
        let gamma = sanitize_text_color_gamma(gamma);
        let base = Self::for_theme(self.id);
        self.text_color_gamma = gamma;
        self.editor_text = apply_text_gamma(base.editor_text, gamma);
        self.gutter_text = apply_text_gamma(base.gutter_text, gamma);
        self.status_same = apply_text_gamma(base.status_same, gamma);
        self.status_modified = apply_text_gamma(base.status_modified, gamma);
        self.status_added = apply_text_gamma(base.status_added, gamma);
        self.status_deleted = apply_text_gamma(base.status_deleted, gamma);
        self.status_conflict = apply_text_gamma(base.status_conflict, gamma);
        self.status_error = apply_text_gamma(base.status_error, gamma);
        self.muted = apply_text_gamma(base.muted, gamma);
        self
    }

    /// Applies this palette's text color gamma to an external foreground color
    /// (such as a syntax-highlighted token or ANSI SGR color).
    pub fn adjust_text_color(&self, color: Color32) -> Color32 {
        apply_text_gamma(color, self.text_color_gamma)
    }

    /// Un-gamma'd accent color for non-text chrome (focus borders, hover button fills).
    pub fn accent_color(&self) -> Color32 {
        Self::for_theme(self.id).status_modified
    }

    /// Un-gamma'd error/warning accent color for non-text chrome borders.
    pub fn error_accent_color(&self) -> Color32 {
        Self::for_theme(self.id).status_error
    }

    pub fn dark() -> Self {
        Self {
            id: ThemeId::Dark,
            diff_color_strength: DiffColorStrength::default(),
            text_color_gamma: DEFAULT_TEXT_COLOR_GAMMA,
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
            text_color_gamma: DEFAULT_TEXT_COLOR_GAMMA,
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

    #[test]
    fn text_gamma_transforms_only_text_colors_and_is_idempotent() {
        let mid = Color32::from_rgb(128, 128, 128);
        assert_eq!(apply_text_gamma(mid, 1.0), mid);
        assert_eq!(apply_text_gamma(Color32::BLACK, 0.5), Color32::BLACK);
        assert_eq!(apply_text_gamma(Color32::WHITE, 0.5), Color32::WHITE);
        let darker = apply_text_gamma(mid, 0.5);
        let brighter = apply_text_gamma(mid, 1.5);
        assert!(darker.r() < mid.r(), "gamma < 1.0 should darken text: {darker:?}");
        assert!(brighter.r() > mid.r(), "gamma > 1.0 should brighten text: {brighter:?}");

        // Translucent colors preserve alpha and stay within premultiplied bounds (rgb <= a).
        let semi = Color32::from_rgba_premultiplied(64, 96, 128, 128);
        for g in [0.5, 1.5] {
            let out = apply_text_gamma(semi, g);
            assert_eq!(out.a(), semi.a());
            assert!(out.r() <= out.a() && out.g() <= out.a() && out.b() <= out.a());
        }
        assert_eq!(apply_text_gamma(Color32::TRANSPARENT, 0.5), Color32::TRANSPARENT);

        let base = Palette::for_theme(ThemeId::Light);
        let adjusted = base.clone().with_text_color_gamma(0.6);
        // Repeated application with the same gamma must be idempotent.
        let adjusted_again = adjusted.clone().with_text_color_gamma(0.6);
        assert_eq!(adjusted.editor_text, adjusted_again.editor_text);
        assert_eq!(adjusted.muted, adjusted_again.muted);

        // Text colors darken under gamma < 1.0.
        assert!(adjusted.editor_text.r() < base.editor_text.r());
        assert!(adjusted.gutter_text.r() < base.gutter_text.r());
        assert!(adjusted.muted.r() < base.muted.r());
        assert!(adjusted.status_same.r() < base.status_same.r());
        assert!(adjusted.status_modified.b() < base.status_modified.b());
        assert!(adjusted.status_added.g() < base.status_added.g());
        assert!(adjusted.status_deleted.r() < base.status_deleted.r());
        assert!(adjusted.status_conflict.r() < base.status_conflict.r());
        assert!(adjusted.status_error.r() < base.status_error.r());

        // Background, border, cursor, and diff-tint colors stay completely untouched.
        assert_eq!(adjusted.editor_bg, base.editor_bg);
        assert_eq!(adjusted.gutter_bg, base.gutter_bg);
        assert_eq!(adjusted.gutter_border, base.gutter_border);
        assert_eq!(adjusted.link_map_bg, base.link_map_bg);
        assert_eq!(adjusted.active_line_tint, base.active_line_tint);
        assert_eq!(adjusted.selection_bg, base.selection_bg);
        assert_eq!(adjusted.search_match_bg, base.search_match_bg);
        assert_eq!(adjusted.cursor, base.cursor);
        assert_eq!(adjusted.accent_color(), base.status_modified);
        assert_eq!(adjusted.error_accent_color(), base.status_error);
        for kind in [
            ChunkVisual::Insert,
            ChunkVisual::Delete,
            ChunkVisual::Replace,
            ChunkVisual::Conflict,
            ChunkVisual::Moved,
        ] {
            assert_eq!(adjusted.line_bg(kind, false), base.line_bg(kind, false));
            assert_eq!(adjusted.inline_bg(kind), base.inline_bg(kind));
            assert_eq!(adjusted.link_fill(kind, false), base.link_fill(kind, false));
            assert_eq!(adjusted.link_stroke(kind, false), base.link_stroke(kind, false));
            assert_eq!(adjusted.map_color(kind), base.map_color(kind));
        }
    }

    #[test]
    fn font_alpha_and_apply_to_ctx_respect_gamma_and_preserve_backgrounds() {
        assert_eq!(
            font_alpha_from_coverage(false, DEFAULT_LIGHT_FONT_COVERAGE_GAMMA),
            AlphaFromCoverage::LIGHT_MODE_DEFAULT
        );
        assert_eq!(
            font_alpha_from_coverage(true, DEFAULT_DARK_FONT_COVERAGE_GAMMA),
            AlphaFromCoverage::DARK_MODE_DEFAULT
        );
        assert_eq!(
            font_alpha_from_coverage(false, 0.65),
            AlphaFromCoverage::Gamma(0.65)
        );
        assert_eq!(
            font_alpha_from_coverage(true, 1.0),
            AlphaFromCoverage::Linear
        );

        let ctx = egui::Context::default();
        ThemeId::Light.apply_to_ctx(&ctx);
        let default_vis = ctx.style().visuals.clone();

        ThemeId::Light.apply_to_ctx_with_gamma(&ctx, 0.55, 0.7);
        let gamma_vis = ctx.style().visuals.clone();

        assert_eq!(
            gamma_vis.text_alpha_from_coverage,
            AlphaFromCoverage::Gamma(0.7)
        );
        // Text foregrounds darkened.
        assert!(gamma_vis.widgets.noninteractive.fg_stroke.color.r() < default_vis.widgets.noninteractive.fg_stroke.color.r());
        assert!(gamma_vis.widgets.inactive.fg_stroke.color.r() < default_vis.widgets.inactive.fg_stroke.color.r());
        assert!(gamma_vis.widgets.open.fg_stroke.color.r() < default_vis.widgets.open.fg_stroke.color.r());
        assert!(gamma_vis.hyperlink_color.b() < default_vis.hyperlink_color.b());
        // Backgrounds and borders untouched.
        assert_eq!(gamma_vis.panel_fill, default_vis.panel_fill);
        assert_eq!(gamma_vis.window_fill, default_vis.window_fill);
        assert_eq!(gamma_vis.extreme_bg_color, default_vis.extreme_bg_color);
        assert_eq!(gamma_vis.faint_bg_color, default_vis.faint_bg_color);
        assert_eq!(gamma_vis.selection.bg_fill, default_vis.selection.bg_fill);
        assert_eq!(gamma_vis.widgets.inactive.bg_fill, default_vis.widgets.inactive.bg_fill);
        assert_eq!(gamma_vis.widgets.hovered.bg_stroke, default_vis.widgets.hovered.bg_stroke);
    }
}
