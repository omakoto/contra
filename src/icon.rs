use std::sync::{Arc, OnceLock};

use eframe::egui::{
    self, ColorImage, IconData, Id, Image, Response, TextureFilter, TextureHandle, TextureOptions,
    Ui, vec2,
};

/// Freedesktop/Wayland application ID matching `contra.desktop` and the `contra` hicolor icon.
pub const APP_ID: &str = "contra";

const APP_ICON_PNG: &[u8] = include_bytes!("../assets/contra.png");

static DECODED_ICON: OnceLock<Option<Arc<IconData>>> = OnceLock::new();

fn decoded_icon() -> Option<&'static Arc<IconData>> {
    DECODED_ICON
        .get_or_init(|| {
            eframe::icon_data::from_png_bytes(APP_ICON_PNG)
                .ok()
                .map(Arc::new)
        })
        .as_ref()
}

/// Returns the embedded application icon for `ViewportBuilder::with_icon`.
pub fn window_icon() -> Option<Arc<IconData>> {
    decoded_icon().cloned()
}

/// Returns a GPU texture handle for the embedded app icon, uploaded once per `egui::Context`.
pub fn ui_texture(ctx: &egui::Context) -> Option<TextureHandle> {
    let cache_id = Id::new("contra_app_icon_texture");
    if let Some(handle) = ctx.data(|d| d.get_temp::<TextureHandle>(cache_id)) {
        return Some(handle);
    }

    let icon = decoded_icon()?;
    let image = ColorImage::from_rgba_unmultiplied(
        [icon.width as usize, icon.height as usize],
        &icon.rgba,
    );
    let options = TextureOptions {
        mipmap_mode: Some(TextureFilter::Linear),
        ..TextureOptions::LINEAR
    };
    // Call `load_texture` outside `ctx.data_mut` because `load_texture` reads internal
    // context state and would deadlock if invoked while holding the `data_mut` write lock.
    let handle = ctx.load_texture("contra_app_icon", image, options);
    Some(ctx.data_mut(|d| {
        d.get_temp_mut_or_insert_with(cache_id, || handle)
            .clone()
    }))
}

/// Renders the embedded app icon as a square `size x size` logical-point image.
pub fn show_app_icon(ui: &mut Ui, size: f32) -> Option<Response> {
    let texture = ui_texture(ui.ctx())?;
    Some(ui.add(Image::new((texture.id(), vec2(size, size))).alt_text(APP_ID)))
}

/// Returns the bounding rectangle of the first painted shape referencing `target`.
#[cfg(test)]
pub(crate) fn find_texture_bounds(
    shapes: &[egui::epaint::ClippedShape],
    target: egui::TextureId,
) -> Option<egui::Rect> {
    fn visit(shape: &egui::epaint::Shape, target: egui::TextureId) -> Option<egui::Rect> {
        match shape {
            egui::epaint::Shape::Rect(rect) if rect.fill_texture_id() == target => Some(rect.rect),
            egui::epaint::Shape::Mesh(mesh) if mesh.texture_id == target => {
                Some(mesh.calc_bounds())
            }
            egui::epaint::Shape::Vec(nested) => nested.iter().find_map(|s| visit(s, target)),
            _ => None,
        }
    }
    shapes.iter().find_map(|clipped| visit(&clipped.shape, target))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_app_icon_decodes_to_expected_rgba_dimensions() {
        let icon = window_icon().expect("embedded assets/contra.png must decode");
        assert_eq!(icon.width, 256);
        assert_eq!(icon.height, 256);
        assert_eq!(icon.rgba.len(), 256 * 256 * 4);
        // Verify the icon has both transparent rounded corners and opaque interior artwork.
        assert_eq!(
            icon.rgba[3], 0,
            "top-left corner outside rounded tile should be transparent"
        );
        let center_offset = (128 * 256 + 128) * 4;
        assert_eq!(
            icon.rgba[center_offset + 3],
            255,
            "center pixel should be fully opaque"
        );
    }

    #[test]
    fn ui_texture_is_cached_per_egui_context() {
        let ctx_a = egui::Context::default();
        let first_id = {
            let first = ui_texture(&ctx_a).expect("app icon texture should load");
            assert_eq!(first.size(), [256, 256]);
            first.id()
        };
        // Even after dropping the caller's handle, the context retains the cached texture.
        let second = ui_texture(&ctx_a).expect("app icon texture should hit cache");
        assert_eq!(first_id, second.id());

        // An independent egui::Context manages its own texture allocation cleanly.
        let ctx_b = egui::Context::default();
        let other = ui_texture(&ctx_b).expect("second context should load its own texture");
        assert_eq!(other.size(), [256, 256]);
    }
}
