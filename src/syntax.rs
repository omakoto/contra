use std::ops::Range;
use std::path::Path;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use eframe::egui::Color32;
use syntect::highlighting::{HighlightIterator, HighlightState, Highlighter, ThemeSet};
use syntect::parsing::{ParseState, ScopeStack, SyntaxReference, SyntaxSet};

use crate::text_buf::TextBuffer;
use crate::theme::ThemeId;

const CHECKPOINT_STRIDE: usize = 256;
const MAX_HIGHLIGHT_LINE_BYTES: usize = 4096;
const CATCHUP_BUDGET: Duration = Duration::from_millis(6);

pub type SyntaxRow = Vec<(Range<usize>, Color32)>;

struct SyntaxAssets {
    syntax_set: SyntaxSet,
    theme_set: ThemeSet,
}

fn assets() -> &'static SyntaxAssets {
    static ASSETS: OnceLock<SyntaxAssets> = OnceLock::new();
    ASSETS.get_or_init(|| SyntaxAssets {
        syntax_set: SyntaxSet::load_defaults_newlines(),
        theme_set: ThemeSet::load_defaults(),
    })
}

/// Incrementally checkpointed `syntect` highlighter so opening or jumping deep
/// into large files stays responsive.
pub struct SyntaxCache {
    syntax_index: Option<usize>,
    theme_id: ThemeId,
    checkpoints: Vec<(ParseState, HighlightState)>,
    epoch: u64,
}

impl SyntaxCache {
    pub fn new(path: Option<&Path>, first_line: Option<&str>, theme_id: ThemeId) -> Self {
        let syntax_index = detect_syntax_index(path, first_line);
        Self {
            syntax_index,
            theme_id,
            checkpoints: Vec::new(),
            epoch: 0,
        }
    }

    pub fn set_target(&mut self, path: Option<&Path>, first_line: Option<&str>) {
        let next = detect_syntax_index(path, first_line);
        if next != self.syntax_index {
            self.syntax_index = next;
            self.reset();
        }
    }

    pub fn set_theme(&mut self, theme_id: ThemeId) {
        if self.theme_id != theme_id {
            self.theme_id = theme_id;
            self.reset();
        }
    }

    pub fn invalidate_from(&mut self, line: usize) {
        let keep = (line / CHECKPOINT_STRIDE) + 1;
        if self.checkpoints.len() > keep {
            self.checkpoints.truncate(keep);
        }
        self.epoch = self.epoch.wrapping_add(1);
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn is_caught_up_to(&self, line: usize) -> bool {
        self.syntax_index.is_none() || self.checkpoints.len() > line / CHECKPOINT_STRIDE
    }

    pub fn syntax_name(&self) -> &str {
        self.syntax_ref().map(|s| s.name.as_str()).unwrap_or("Plain Text")
    }

    /// Highlights lines in `visible`. When scrolling far beyond the last built
    /// checkpoint, advances only within `CATCHUP_BUDGET` and returns `needs_more = true`.
    pub fn highlight_visible(
        &mut self,
        buf: &TextBuffer,
        visible: Range<usize>,
        default_color: Color32,
    ) -> (Vec<SyntaxRow>, bool) {
        let count = visible.end.saturating_sub(visible.start);
        if count == 0 {
            return (Vec::new(), false);
        }
        let Some(syntax) = self.syntax_ref() else {
            return (vec![Vec::new(); count], false);
        };
        let assets = assets();
        let theme = &assets.theme_set.themes[self.theme_id.syntect_theme()];
        let highlighter = Highlighter::new(theme);

        if self.checkpoints.is_empty() {
            self.checkpoints.push((
                ParseState::new(syntax),
                HighlightState::new(&highlighter, ScopeStack::new()),
            ));
        }

        let target_cp = visible.start / CHECKPOINT_STRIDE;
        let mut scratch = String::new();
        let deadline = Instant::now() + CATCHUP_BUDGET;
        let mut advanced_checkpoints = false;

        while self.checkpoints.len() <= target_cp {
            let start_line = (self.checkpoints.len() - 1) * CHECKPOINT_STRIDE;
            let (mut parse_state, mut hl_state) = self.checkpoints.last().unwrap().clone();
            let end_line = (start_line + CHECKPOINT_STRIDE).min(buf.editor_line_count());
            for line_idx in start_line..end_line {
                advance_line(buf, line_idx, &mut scratch, &assets.syntax_set, &highlighter, &mut parse_state, &mut hl_state);
            }
            self.checkpoints.push((parse_state, hl_state));
            advanced_checkpoints = true;
            if Instant::now() >= deadline && self.checkpoints.len() <= target_cp {
                return (plain_spans(buf, visible, default_color), true);
            }
        }
        if advanced_checkpoints {
            self.epoch = self.epoch.wrapping_add(1);
        }

        let base_line = target_cp * CHECKPOINT_STRIDE;
        let (mut parse_state, mut hl_state) = self.checkpoints[target_cp].clone();
        for line_idx in base_line..visible.start {
            advance_line(buf, line_idx, &mut scratch, &assets.syntax_set, &highlighter, &mut parse_state, &mut hl_state);
        }

        let mut rows = Vec::with_capacity(count);
        for line_idx in visible {
            let text = buf.line_text(line_idx);
            let raw_len = text.len();
            if raw_len == 0 {
                rows.push(Vec::new());
            } else if raw_len > MAX_HIGHLIGHT_LINE_BYTES {
                rows.push(vec![(0..raw_len, default_color)]);
            } else {
                scratch.clear();
                scratch.push_str(&text);
                scratch.push('\n');
                if let Ok(ops) = parse_state.parse_line(&scratch, &assets.syntax_set) {
                    let mut spans = Vec::new();
                    let mut byte_pos = 0usize;
                    for (style, piece) in HighlightIterator::new(&mut hl_state, &ops, &scratch, &highlighter) {
                        let piece_end = (byte_pos + piece.len()).min(raw_len);
                        if byte_pos < piece_end {
                            let color = Color32::from_rgb(
                                style.foreground.r,
                                style.foreground.g,
                                style.foreground.b,
                            );
                            spans.push((byte_pos..piece_end, color));
                        }
                        byte_pos += piece.len();
                    }
                    rows.push(spans);
                } else {
                    rows.push(vec![(0..raw_len, default_color)]);
                }
            }
            let next_line = line_idx + 1;
            if next_line % CHECKPOINT_STRIDE == 0 && next_line / CHECKPOINT_STRIDE == self.checkpoints.len() {
                self.checkpoints.push((parse_state.clone(), hl_state.clone()));
            }
        }

        (rows, false)
    }

    fn reset(&mut self) {
        self.checkpoints.clear();
        self.epoch = self.epoch.wrapping_add(1);
    }

    fn syntax_ref(&self) -> Option<&'static SyntaxReference> {
        let idx = self.syntax_index?;
        assets().syntax_set.syntaxes().get(idx)
    }
}

fn advance_line(
    buf: &TextBuffer,
    line_idx: usize,
    scratch: &mut String,
    syntax_set: &SyntaxSet,
    highlighter: &Highlighter<'_>,
    parse_state: &mut ParseState,
    hl_state: &mut HighlightState,
) {
    let text = buf.line_text(line_idx);
    if text.len() > MAX_HIGHLIGHT_LINE_BYTES {
        return;
    }
    scratch.clear();
    scratch.push_str(&text);
    scratch.push('\n');
    if let Ok(ops) = parse_state.parse_line(scratch, syntax_set) {
        for _ in HighlightIterator::new(hl_state, &ops, scratch, highlighter) {}
    }
}

fn plain_spans(
    buf: &TextBuffer,
    visible: Range<usize>,
    default_color: Color32,
) -> Vec<SyntaxRow> {
    visible
        .map(|line_idx| {
            let len = buf.line_text(line_idx).len();
            if len == 0 {
                Vec::new()
            } else {
                vec![(0..len, default_color)]
            }
        })
        .collect()
}

fn detect_syntax_index(path: Option<&Path>, first_line: Option<&str>) -> Option<usize> {
    let ss = &assets().syntax_set;
    let found = path
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .and_then(|name| ss.find_syntax_by_token(name))
        .or_else(|| {
            path.and_then(|p| p.extension())
                .and_then(|e| e.to_str())
                .and_then(|ext| ss.find_syntax_by_extension(ext))
        })
        .or_else(|| first_line.and_then(|line| ss.find_syntax_by_first_line(line)))?;
    if found.name == "Plain Text" {
        return None;
    }
    ss.syntaxes().iter().position(|s| s.name == found.name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_theme_maps_to_a_bundled_syntect_theme() {
        let themes = &assets().theme_set.themes;
        for &id in ThemeId::ALL {
            assert!(
                themes.contains_key(id.syntect_theme()),
                "missing bundled syntect theme '{}' for {:?}",
                id.syntect_theme(),
                id
            );
        }
    }
}
