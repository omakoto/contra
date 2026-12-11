use eframe::egui::{Color32, Visuals};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChunkVisual {
    Insert,
    Delete,
    Replace,
    Conflict,
}

#[derive(Clone, Debug)]
pub struct Palette {
    pub dark: bool,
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
}

impl Palette {
    pub fn for_visuals(visuals: &Visuals) -> Self {
        if visuals.dark_mode {
            Self::dark()
        } else {
            Self::light()
        }
    }

    pub fn dark() -> Self {
        Self {
            dark: true,
            editor_bg: Color32::from_rgb(28, 31, 36),
            editor_text: Color32::from_rgb(218, 224, 232),
            gutter_bg: Color32::from_rgb(23, 26, 31),
            gutter_text: Color32::from_rgb(112, 122, 138),
            gutter_border: Color32::from_rgb(52, 58, 68),
            link_map_bg: Color32::from_rgb(22, 24, 29),
            active_line_tint: Color32::from_rgba_unmultiplied(255, 255, 255, 11),
            selection_bg: Color32::from_rgba_unmultiplied(82, 139, 255, 92),
            search_match_bg: Color32::from_rgba_unmultiplied(240, 192, 64, 96),
            cursor: Color32::from_rgb(235, 240, 248),
            status_same: Color32::from_rgb(138, 148, 162),
            status_modified: Color32::from_rgb(116, 178, 255),
            status_added: Color32::from_rgb(118, 214, 132),
            status_deleted: Color32::from_rgb(235, 130, 130),
            status_conflict: Color32::from_rgb(255, 118, 118),
            status_error: Color32::from_rgb(255, 178, 92),
            muted: Color32::from_rgb(130, 140, 155),
        }
    }

    pub fn light() -> Self {
        Self {
            dark: false,
            editor_bg: Color32::from_rgb(252, 252, 253),
            editor_text: Color32::from_rgb(32, 36, 42),
            gutter_bg: Color32::from_rgb(241, 243, 246),
            gutter_text: Color32::from_rgb(122, 130, 142),
            gutter_border: Color32::from_rgb(210, 214, 222),
            link_map_bg: Color32::from_rgb(237, 239, 243),
            active_line_tint: Color32::from_rgba_unmultiplied(0, 0, 0, 10),
            selection_bg: Color32::from_rgba_unmultiplied(64, 132, 244, 72),
            search_match_bg: Color32::from_rgba_unmultiplied(245, 196, 48, 128),
            cursor: Color32::from_rgb(24, 28, 34),
            status_same: Color32::from_rgb(106, 114, 126),
            status_modified: Color32::from_rgb(26, 98, 196),
            status_added: Color32::from_rgb(32, 128, 52),
            status_deleted: Color32::from_rgb(184, 52, 52),
            status_conflict: Color32::from_rgb(196, 32, 32),
            status_error: Color32::from_rgb(176, 102, 16),
            muted: Color32::from_rgb(112, 120, 132),
        }
    }

    fn base_rgb(&self, kind: ChunkVisual) -> (u8, u8, u8) {
        if self.dark {
            match kind {
                ChunkVisual::Insert => (72, 184, 96),
                ChunkVisual::Delete => (196, 96, 96),
                ChunkVisual::Replace => (76, 142, 232),
                ChunkVisual::Conflict => (232, 76, 86),
            }
        } else {
            match kind {
                ChunkVisual::Insert => (116, 214, 128),
                ChunkVisual::Delete => (224, 138, 138),
                ChunkVisual::Replace => (116, 174, 244),
                ChunkVisual::Conflict => (240, 106, 106),
            }
        }
    }

    pub fn line_bg(&self, kind: ChunkVisual, active: bool) -> Color32 {
        let (r, g, b) = self.base_rgb(kind);
        let alpha = match (self.dark, active) {
            (true, false) => 40,
            (true, true) => 70,
            (false, false) => 56,
            (false, true) => 96,
        };
        Color32::from_rgba_unmultiplied(r, g, b, alpha)
    }

    pub fn inline_bg(&self, kind: ChunkVisual) -> Color32 {
        let (r, g, b) = self.base_rgb(kind);
        let alpha = if self.dark { 108 } else { 132 };
        Color32::from_rgba_unmultiplied(r, g, b, alpha)
    }

    pub fn link_fill(&self, kind: ChunkVisual, active: bool) -> Color32 {
        let (r, g, b) = self.base_rgb(kind);
        let alpha = match (self.dark, active) {
            (true, false) => 62,
            (true, true) => 112,
            (false, false) => 84,
            (false, true) => 136,
        };
        Color32::from_rgba_unmultiplied(r, g, b, alpha)
    }

    pub fn link_stroke(&self, kind: ChunkVisual, active: bool) -> Color32 {
        let (r, g, b) = self.base_rgb(kind);
        let alpha = if active { 235 } else { 145 };
        Color32::from_rgba_unmultiplied(r, g, b, alpha)
    }

    pub fn map_color(&self, kind: ChunkVisual) -> Color32 {
        let (r, g, b) = self.base_rgb(kind);
        Color32::from_rgb(r, g, b)
    }
}
