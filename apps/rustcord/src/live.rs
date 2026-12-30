//! The pictures of a stream or a video, from the thread that decodes them
//! straight onto the screen. Only the first one, and one of another size, has
//! to wait for the app's UI: that makes its texture and lays it out. Every
//! other one just changes what the texture holds, and the window is painted
//! again as it was (`eframe::live`).

use eframe::egui::epaint::VideoImage;
use eframe::egui::{self, TextureHandle, TextureId};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// What is written around the picture (its frame rate, how far a video is)
/// is drawn again this often.
const AROUND: Duration = Duration::from_secs(1);

#[derive(Clone, Default)]
pub struct Live(Arc<Mutex<Inner>>);

#[derive(Default)]
struct Inner {
    texture: Option<(TextureId, [usize; 2])>,
    /// The newest picture that went to the screen by itself.
    shown: Option<u64>,
    /// When the app's UI was last asked to run.
    ui: Option<Instant>,
}

impl Live {
    fn inner(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Picture number `seq` is ready (`None`: it can't be shown).
    pub fn arrived(&self, ctx: &egui::Context, image: Option<VideoImage>, seq: u64) {
        let Some(image) = image else { return };
        let mut inner = self.inner();
        let texture = inner.texture.filter(|(_, size)| *size == image.size);
        if let Some((id, _)) = texture {
            inner.shown = Some(seq);
            eframe::live::show(id, image);
        }
        let now = Instant::now();
        let ui = texture.is_none() || inner.ui.is_none_or(|at| now - at >= AROUND);
        if ui {
            inner.ui = Some(now);
        }
        drop(inner);
        if ui {
            ctx.request_repaint();
        }
    }

    /// The app's UI is running: picture `seq` in `slot`, unless it got there by itself.
    pub fn upload(&self, ctx: &egui::Context, slot: &mut Option<TextureHandle>, name: &str, image: Option<VideoImage>, seq: u64) {
        let Some(image) = image else { return };
        let mut inner = self.inner();
        let size = image.size;
        if slot.as_ref().is_some_and(|t| inner.texture == Some((t.id(), size))) && inner.shown == Some(seq) {
            return;
        }
        crate::golive::show(ctx, slot, name, image);
        inner.texture = slot.as_ref().map(|t| (t.id(), size));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::epaint::VideoPixels;

    fn picture(size: [usize; 2]) -> Option<VideoImage> {
        Some(VideoImage { size, pixels: VideoPixels::Rgba(Arc::new(vec![9; size[0] * size[1] * 4])), mirrored: false })
    }

    #[test]
    fn only_the_first_picture_and_a_new_size_need_the_ui() {
        let (ctx, live) = (egui::Context::default(), Live::default());
        let mut slot = None;
        live.arrived(&ctx, picture([4, 2]), 1);
        assert_eq!(live.inner().shown, None);
        live.upload(&ctx, &mut slot, "t", picture([4, 2]), 1);
        let id = slot.as_ref().unwrap().id();
        live.arrived(&ctx, picture([4, 2]), 2);
        assert_eq!(live.inner().shown, Some(2));
        // The stream changes its size: the texture isn't painted with it until the UI knows.
        live.arrived(&ctx, picture([8, 4]), 3);
        assert_eq!(live.inner().shown, Some(2));
        live.upload(&ctx, &mut slot, "t", picture([8, 4]), 3);
        assert_eq!((slot.as_ref().unwrap().id(), slot.as_ref().unwrap().size()), (id, [8, 4]));
        live.arrived(&ctx, picture([8, 4]), 4);
        assert_eq!(live.inner().shown, Some(4));
    }
}
