//! The Home (Direct Messages) button at the top of the server list:
//! RustCord's crab, in the text's colour on a tile like the servers' at rest,
//! and white on RustCord's orange while hovered or selected (as Discord's own
//! logo turns white on blurple).

use crate::style::Theme;
use eframe::egui::{self, Color32, Rect, TextureHandle, TextureOptions, Ui};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// The crab of RustCord's icon on its own, white.
pub const LOGO: &[u8] = include_bytes!("../../assets/rustcord-mark.svg");

/// The logo's box on the 40 px tile.
const LOGO_SIZE: f32 = 26.0;

/// The icon's orange, halfway down.
const ORANGE: Color32 = Color32::from_rgb(0xe8, 0x4a, 0x1e);

/// The logo's textures by size in pixels: one per zoom, and the bigger
/// ones the macOS theme's Dock grows it to.
#[derive(Clone, Default)]
struct Textures(Arc<Mutex<HashMap<u32, TextureHandle>>>);

/// The logo, white, `px` pixels square, rasterised the first time it's asked for.
fn logo(ctx: &egui::Context, px: u32) -> Option<TextureHandle> {
    let cache: Textures = ctx.data_mut(|d| d.get_temp_mut_or_default::<Textures>(egui::Id::new("home_logo_textures")).clone());
    let mut textures = cache.0.lock().ok()?;
    if let Some(t) = textures.get(&px) {
        return Some(t.clone());
    }
    let image = egui_extras::image::load_svg_bytes_with_size(LOGO, Some(egui::SizeHint::Size(px, px)))
        .map_err(|e| log::warn!("home logo: {e}"))
        .ok()?;
    let tex = ctx.load_texture(format!("rustcord-logo-{px}"), image, TextureOptions::LINEAR);
    textures.insert(px, tex.clone());
    Some(tex)
}

/// The size the logo is drawn at, in pixels: `scale` (how much the Dock
/// grows the tile) in quarter steps, so the few sizes it passes through are
/// each rasterised once and never scaled up.
fn logo_px(pixels_per_point: f32, scale: f32) -> u32 {
    (LOGO_SIZE * pixels_per_point * super::dock::sharp_step(scale)).round().max(1.0) as u32
}

/// Paint the Home tile at `rest` (as laid out; the Dock's transform, if any,
/// is applied around this), drawn `scale` times its size, `hot` while
/// hovered or selected.
pub fn paint(ui: &Ui, t: &Theme, rest: Rect, scale: f32, hot: bool) {
    super::fill_squircle(ui.painter(), rest, if hot { ORANGE } else { super::sidebar::rail_tile() });
    let Some(tex) = logo(ui.ctx(), logo_px(ui.ctx().pixels_per_point(), scale)) else { return };
    let r = ui.painter().round_rect_to_pixels(Rect::from_center_size(rest.center(), egui::vec2(LOGO_SIZE, LOGO_SIZE)));
    ui.painter().image(tex.id(), r, Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)), if hot { Color32::WHITE } else { t.text_normal });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whole sizes per zoom, quarter steps while the Dock grows it, never
    /// smaller than drawn.
    #[test]
    fn logo_sizes() {
        assert_eq!(logo_px(1.0, 1.0), 26);
        assert_eq!(logo_px(1.25, 1.0), 33);
        assert_eq!(logo_px(1.0, 1.1), 33);
        assert_eq!(logo_px(1.0, 1.5), 39);
        assert_eq!(logo_px(2.0, 1.5), 78);
        for s in [1.0, 1.01, 1.2, 1.26, 1.49, 1.5] {
            assert!(logo_px(1.5, s) as f32 >= 26.0 * 1.5 * s - 0.5, "{s}");
        }
    }

    /// The logo rasterises: a white face, eyes and corners the tile shows through.
    #[test]
    fn logo_rasterises() {
        let img = egui_extras::image::load_svg_bytes_with_size(LOGO, Some(egui::SizeHint::Size(48, 48))).unwrap();
        assert_eq!(img.size, [48, 48]);
        let at = |x: usize, y: usize| img.pixels[y * 48 + x];
        assert_eq!(at(0, 0).a(), 0);
        assert_eq!(at(24, 30), Color32::WHITE);
        assert_eq!((at(17, 29).a(), at(30, 29).a()), (0, 0));
    }
}
