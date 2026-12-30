//! RustCord: a video's next picture goes onto the screen without running the
//! app's UI. Nothing else in the window changes with it, so the last frame is
//! painted again with the texture's new contents: no layout, no text, no
//! tessellation, and the vertices the graphics card has already.

use egui::epaint::{Shape, VideoImage};
use egui::{TextureId, TextureOptions};
use std::sync::{Mutex, PoisonError};

struct State {
    /// The newest picture of each texture, not on the graphics card yet.
    pending: Vec<(TextureId, VideoImage)>,
    /// The event loop has been told.
    asked: bool,
    wake: Option<Box<dyn Fn() + Send>>,
    /// The textures of the windows inside the app's own frame (immediate
    /// viewports): those are only painted by running the UI.
    nested: Vec<TextureId>,
}

static STATE: Mutex<State> = Mutex::new(State {
    pending: Vec::new(),
    asked: false,
    wake: None,
    nested: Vec::new(),
});

fn state() -> std::sync::MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Show `image` in the texture `id`, from any thread. The texture must have a
/// picture of the same size already. While it isn't on screen this costs next
/// to nothing: the newest picture waits for the next frame.
pub fn show(id: TextureId, image: VideoImage) {
    let mut state = state();
    match state.pending.iter_mut().find(|(known, _)| *known == id) {
        Some((_, waiting)) => *waiting = image,
        None => state.pending.push((id, image)),
    }
    if !std::mem::replace(&mut state.asked, true) {
        if let Some(wake) = &state.wake {
            wake();
        }
    }
}

pub(crate) fn set_wake(wake: impl Fn() + Send + 'static) {
    state().wake = Some(Box::new(wake));
}

/// The pending pictures' textures, and whether one of them is in a nested window.
pub(crate) fn waiting() -> (Vec<TextureId>, bool) {
    let state = state();
    let ids: Vec<_> = state.pending.iter().map(|(id, _)| *id).collect();
    let nested = ids.iter().any(|id| state.nested.contains(id));
    (ids, nested)
}

/// Moves every pending picture into its texture. Returns those textures.
pub(crate) fn upload(painter: &mut egui_glow::Painter) -> Vec<TextureId> {
    let pending = {
        let mut state = state();
        state.asked = false;
        std::mem::take(&mut state.pending)
    };
    let mut ids = Vec::with_capacity(pending.len());
    for (id, image) in pending {
        // (Freed meanwhile, or not made yet: its first picture is still to come.)
        if painter.texture(id).is_some() {
            painter.set_texture(id, &egui::epaint::ImageDelta::full(image, TextureOptions::LINEAR));
            ids.push(id);
        }
    }
    ids
}

/// The app's UI is about to run: nested windows are painted anew.
pub(crate) fn forget_nested() {
    state().nested.clear();
}

pub(crate) fn nested(primitives: &[egui::ClippedPrimitive]) {
    let mut state = state();
    for primitive in primitives {
        if let egui::epaint::Primitive::Mesh(mesh) = &primitive.primitive {
            if mesh.texture_id != TextureId::default() && !state.nested.contains(&mesh.texture_id) {
                state.nested.push(mesh.texture_id);
            }
        }
    }
}

/// Whether `shape` is painted with one of `ids`.
pub(crate) fn uses(shape: &Shape, ids: &[TextureId]) -> bool {
    match shape {
        Shape::Vec(shapes) => shapes.iter().any(|shape| uses(shape, ids)),
        shape => {
            let id = shape.texture_id();
            id != TextureId::default() && ids.contains(&id)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::epaint::VideoPixels;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[test]
    fn the_newest_picture_waits_and_the_event_loop_is_told_once() {
        let told = Arc::new(AtomicUsize::new(0));
        let count = told.clone();
        set_wake(move || {
            count.fetch_add(1, Ordering::Relaxed);
        });
        let picture = |light: u8| VideoImage { size: [1, 1], pixels: VideoPixels::Rgba(Arc::new(vec![light; 4])), mirrored: false };
        let (a, b) = (TextureId::Managed(1), TextureId::Managed(2));
        show(a, picture(1));
        show(a, picture(2));
        show(b, picture(3));
        assert_eq!(told.load(Ordering::Relaxed), 1);
        assert_eq!(waiting(), (vec![a, b], false));
        assert!(state().pending[0].1 == picture(2));

        let mut mesh = egui::Mesh::with_texture(b);
        mesh.add_rect_with_uv(egui::Rect::EVERYTHING, egui::Rect::NOTHING, egui::Color32::WHITE);
        let shape = Shape::Vec(vec![Shape::Noop, Shape::Mesh(mesh.clone())]);
        assert!(uses(&shape, &[a, b]) && !uses(&shape, &[a]));
        let primitive = egui::ClippedPrimitive { clip_rect: egui::Rect::EVERYTHING, primitive: egui::epaint::Primitive::Mesh(mesh) };
        nested(&[primitive]);
        assert!(waiting().1);
        forget_nested();
        assert!(!waiting().1);
    }
}
