//! Discord's media viewer (web, read 2026-12-14): the picture over a dark
//! scrim; the author and time at the top left; Zoom, Forward, Save, Open in
//! Browser and More at the top right beside Close; Previous / Next and a
//! strip of thumbnails when the message has more than one picture.
//!
//! Discord draws it in its Midnight colours whatever the app's theme, and
//! so does RustCord.

use super::guild_menu::{draw_menu_at, item, Row};
use crate::app::RustCord;
use crate::features::MediaView;
use crate::style::{icon, Theme};
use eframe::egui::{self, pos2, vec2, Color32, CursorIcon, Key, Order, Pos2, Rect, Rounding, Sense, Stroke, Ui, Vec2};

/// Discord's Midnight `--background-surface-highest`, `--interactive-text-*`,
/// `--text-muted`, `--border-muted` and `--background-mod-muted / -subtle`.
const SURFACE: Color32 = Color32::from_rgb(23, 24, 27);
const ICON: Color32 = Color32::from_rgb(150, 151, 158);
const ICON_HOVER: Color32 = Color32::from_rgb(220, 220, 223);
const TIME: Color32 = Color32::from_rgb(129, 130, 138);

fn border() -> Color32 {
    Color32::from_rgba_unmultiplied(151, 151, 159, 41)
}

fn hover_fill() -> Color32 {
    Color32::from_rgba_unmultiplied(151, 151, 159, 20)
}

fn press_fill() -> Color32 {
    Color32::from_rgba_unmultiplied(151, 151, 159, 31)
}

/// How much bigger "Zoom In" (or a click on the picture) shows it: Discord's 2.5×.
const ZOOM: f32 = 2.5;
/// The zoom slider's far end: each of the picture's own pixels this many
/// points wide, or this many times its fitted size, whichever is more.
/// Zooming goes past it (see `FARTHEST`).
const CLOSEST: f32 = 16.0;
/// The most the picture zooms in: a billion times its fitted size, far past
/// anything a person can use. Zoom in has no smaller limit than that; the
/// picture never gets smaller than the whole picture, so it cannot vanish.
const FARTHEST: f32 = 1.0e9;
/// A drag this short is a click with an unsteady hand.
const BOX_MIN: f32 = 12.0;

/// The zoom to use, from the one asked for: never under the whole picture
/// (`1`, so it cannot vanish), and with no upper limit except what a 32-bit
/// float holds (`FARTHEST`). A value that is not a number keeps the zoom as it was.
fn zoom_scale(wanted: f32, current: f32) -> f32 {
    if wanted.is_nan() { current } else { wanted.clamp(1.0, FARTHEST) }
}

/// How the picture is looked at.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Look {
    /// Times its fitted size (1: the whole picture shows).
    scale: f32,
    /// Its middle, from the middle of the room for it.
    offset: Vec2,
    /// Quarter turns clockwise, and mirrored (before turning).
    turns: u8,
    mirrored: bool,
}

impl Default for Look {
    fn default() -> Self {
        Self { scale: 1.0, offset: Vec2::ZERO, turns: 0, mirrored: false }
    }
}

impl Look {
    fn zoomed(&self) -> bool {
        self.scale > 1.001
    }

    /// Zoomed to `scale` with what is at `at` (from the room's middle) staying there.
    fn zoom_at(&mut self, scale: f32, at: Vec2) {
        let scale = zoom_scale(scale, self.scale);
        self.offset = at - (at - self.offset) * (scale / self.scale);
        if !self.offset.is_finite() {
            self.offset = Vec2::ZERO;
        }
        self.scale = scale;
    }

    /// Zoomed so that `part` of the window (from the room's middle) fills `room`.
    fn zoom_to(&mut self, part: Rect, room: Vec2) {
        let scale = zoom_scale(self.scale * (room.x / part.width()).min(room.y / part.height()), self.scale);
        self.offset = (self.offset - part.center().to_vec2()) * (scale / self.scale);
        if !self.offset.is_finite() {
            self.offset = Vec2::ZERO;
        }
        self.scale = scale;
    }

    /// The whole picture again, still turned the way it is.
    fn fit(&mut self) {
        (self.scale, self.offset) = (1.0, Vec2::ZERO);
    }

    /// Keeps the picture (`size` as shown) over the window's middle, and in
    /// the middle while it is smaller than the window.
    fn hold(&mut self, size: Vec2, window: Vec2) {
        for d in 0..2 {
            let spare = ((size[d] - window[d]) / 2.0).max(0.0);
            // (Past its edge by up to a quarter of the window, so the edges
            // aren't under the buttons.)
            let most = if spare > 0.0 { spare + window[d] / 4.0 } else { 0.0 };
            self.offset[d] = self.offset[d].clamp(-most, most);
        }
    }
}

#[cfg(test)]
mod look_tests {
    use super::*;

    #[test]
    fn zooming_keeps_the_spot_under_the_pointer() {
        let mut look = Look::default();
        let at = vec2(120.0, -40.0);
        look.zoom_at(4.0, at);
        // The picture's point there: (at - offset) / scale, before and after.
        assert!(((at - look.offset) / look.scale - at).length() < 0.001);
        look.zoom_at(9.0, at);
        assert!(((at - look.offset) / look.scale - at).length() < 0.001);
        look.zoom_at(100.0, at);
        assert_eq!(look.scale, 100.0);
        look.fit();
        assert_eq!(look, Look::default());
    }

    #[test]
    fn a_box_drawn_on_the_picture_fills_the_room() {
        let mut look = Look::default();
        let part = Rect::from_center_size(pos2(100.0, 50.0), vec2(80.0, 40.0));
        look.zoom_to(part, vec2(800.0, 600.0));
        assert_eq!(look.scale, 10.0);
        // Its middle is in the room's middle now.
        assert_eq!(look.offset, vec2(-1000.0, -500.0));
    }

    #[test]
    fn the_picture_stays_in_sight() {
        let mut look = Look { offset: vec2(9000.0, 50.0), ..Default::default() };
        look.hold(vec2(2000.0, 300.0), vec2(1000.0, 800.0));
        assert_eq!(look.offset, vec2(750.0, 0.0));
    }

    #[test]
    fn zoom_in_has_no_hard_limit() {
        // Zoom in for a long while: it passes the old 12× and 16× caps.
        let mut look = Look::default();
        for _ in 0..40 {
            look.zoom_at(look.scale * ZOOM, Vec2::ZERO);
        }
        assert!(look.scale > 1_000_000.0, "zooms far past the old limits: {}", look.scale);
        // Zoom out stops at the whole picture: it cannot vanish.
        look.zoom_at(0.0001, Vec2::ZERO);
        assert_eq!(look.scale, 1.0);
        assert_eq!(look.offset, Vec2::ZERO);
        // Even a huge box zoom stays finite.
        let mut look = Look::default();
        look.zoom_to(Rect::from_center_size(pos2(0.0, 0.0), vec2(0.001, 0.001)), vec2(800.0, 600.0));
        assert!(look.scale.is_finite() && look.offset.is_finite());
    }
}

/// The attachment ID in a Discord CDN link
/// (`…/attachments/{channel}/{attachment}/{file}`).
fn attachment_id(link: &str) -> Option<u64> {
    let rest = link.split_once("/attachments/")?.1;
    let mut parts = rest.split('/');
    parts.next()?.parse::<u64>().ok()?;
    parts.next()?.parse().ok()
}

#[test]
fn attachment_ids_come_from_the_link() {
    assert_eq!(attachment_id("https://cdn.discordapp.com/attachments/12/34/cat.png?ex=1"), Some(34));
    assert_eq!(attachment_id("https://media.discordapp.net/attachments/12/34/cat.png"), Some(34));
    assert_eq!(attachment_id("https://example.com/cat.png"), None);
}

/// "View Details" › Size: Discord hands its file-size formatter kilobytes
/// where it expects megabytes, so the viewer counts whole megabytes, rounded
/// up ("1 MB" for a 5 KB picture), and gigabytes from 1000 MB.
fn details_size(bytes: u64) -> String {
    let mb = bytes.div_ceil(1_000_000);
    if mb < 1000 {
        crate::i18n::trf("{n} MB", &[("n", &mb)])
    } else {
        crate::i18n::trf("{n} GB", &[("n", &((mb as f64 / 1000.0).round() as u64))])
    }
}

#[test]
fn details_sizes_read_like_discord() {
    assert_eq!(details_size(4_635), "1 MB");
    assert_eq!(details_size(1_500_000), "2 MB");
    assert_eq!(details_size(15_000_000), "15 MB");
    assert_eq!(details_size(2_400_000_000), "2 GB");
}

/// What the More menu picked.
#[derive(Clone, Copy)]
enum MoreAct {
    CopyImage,
    CopyLink,
    /// A "View Details" row: copies its value (0 file name, 1 size, 2 alt text).
    CopyDetail(u8),
    CopyId,
}

/// The toolbar's buttons, left to right.
#[derive(Clone, Copy, PartialEq)]
enum Tool {
    ZoomOut,
    ZoomIn,
    Forward,
    Save,
    Open,
    More,
}

/// Where the More menu is open: its top left and the pass it opened on.
type MoreMenu = (Pos2, u64);

thread_local! {
    /// The menu's colours (Midnight), made once.
    static MIDNIGHT: Theme = Theme::preset("onyx");
}

/// A 40 px round-cornered button (Close, Previous, Next): the surface, a
/// 1 px border inside it, and the 20 px icon brightening on hover.
fn round_button(ui: &Ui, rect: Rect, id: egui::Id, glyph: &str, tip: &str) -> egui::Response {
    let resp = ui.interact(rect, id, Sense::click()).on_hover_cursor(CursorIcon::PointingHand);
    super::a11y(&resp, egui::WidgetType::Button, crate::i18n::tr(tip));
    let p = ui.painter();
    p.rect_filled(rect, 12.0, SURFACE);
    let inner = rect.shrink(1.0);
    if resp.is_pointer_button_down_on() {
        p.rect_filled(inner, 11.0, press_fill());
    } else if resp.hovered() {
        p.rect_filled(inner, 11.0, hover_fill());
    }
    p.rect_stroke(inner, 11.0, Stroke::new(1.0_f32, border()));
    super::paint_icon(p, Rect::from_center_size(rect.center(), vec2(20.0, 20.0)), glyph, if resp.hovered() { ICON_HOVER } else { ICON });
    resp.on_hover_text(crate::i18n::tr(tip))
}

/// Whether `link` is a file on Discord's own servers (nowhere else is asked
/// for a picture just because you zoomed in).
fn on_discord(link: &str) -> bool {
    ["https://cdn.discordapp.com/", "https://media.discordapp.net/", "https://images-ext-1.discordapp.net/", "https://images-ext-2.discordapp.net/"].iter().any(|host| link.starts_with(host))
}

/// A quarter turn clockwise, all of the picture in sight again.
fn turn(look: &mut Look) {
    look.turns = (look.turns + 1) % 4;
    look.fit();
}

/// The controls under the picture, their top middle at `top`: a slider from
/// the whole picture to the closest with - and + beside it, how big it is
/// (click: its own size, 100%), turning and mirroring.
fn zoom_bar(ui: &Ui, top: Pos2, look: &mut Look, actual: f32, closest: f32) {
    const SLIDER: f32 = 160.0;
    let width = 4.0 + 32.0 + 8.0 + SLIDER + 8.0 + 32.0 + 60.0 + 36.0 * 2.0 + 4.0;
    let bar = Rect::from_min_size(pos2((top.x - width / 2.0).round(), top.y), vec2(width, 40.0));
    let p = ui.painter();
    p.rect_filled(bar, 12.0, SURFACE);
    p.rect_stroke(bar.shrink(0.5), 11.5, Stroke::new(1.0_f32, border()));
    // (A click between the buttons isn't one on the picture.)
    ui.interact(bar, egui::Id::new("media_viewer_zoom_bar"), Sense::click_and_drag());
    let button = |left: f32, w: f32, key: &str, tip: &str| -> (Rect, Color32, bool) {
        let rect = Rect::from_min_size(pos2(left, bar.top() + 4.0), vec2(w, 32.0));
        let resp = ui.interact(rect, egui::Id::new(("media_viewer_zoom", key)), Sense::click()).on_hover_cursor(CursorIcon::PointingHand);
        super::a11y(&resp, egui::WidgetType::Button, crate::i18n::tr(tip));
        if resp.is_pointer_button_down_on() {
            p.rect_filled(rect, 8.0, press_fill());
        } else if resp.hovered() {
            p.rect_filled(rect, 8.0, hover_fill());
        }
        let color = if resp.hovered() { ICON_HOVER } else { ICON };
        (rect, color, resp.on_hover_text(crate::i18n::tr(tip)).clicked())
    };
    let line = |c: Pos2, half: Vec2, color: Color32| p.line_segment([c - half, c + half], Stroke::new(2.0_f32, color));
    let mut x = bar.left() + 4.0;
    let (r, color, out) = button(x, 32.0, "out", "Zoom Out");
    line(r.center(), vec2(6.0, 0.0), color);
    x += 32.0 + 8.0;
    // The slider goes by doublings, so each step looks as big as the last.
    let rail = Rect::from_min_size(pos2(x, bar.center().y - 2.0), vec2(SLIDER, 4.0));
    let resp = ui.interact(rail.expand2(vec2(6.0, 14.0)), egui::Id::new("media_viewer_zoom_slider"), Sense::click_and_drag()).on_hover_cursor(CursorIcon::PointingHand);
    super::a11y(&resp, egui::WidgetType::Slider, crate::i18n::tr("Zoom"));
    if let Some(at) = resp.interact_pointer_pos().filter(|_| resp.is_pointer_button_down_on() || resp.dragged()) {
        let share = ((at.x - rail.left()) / rail.width()).clamp(0.0, 1.0);
        look.zoom_at(closest.powf(share), Vec2::ZERO);
    }
    x += SLIDER + 8.0;
    let (r, color, closer) = button(x, 32.0, "in", "Zoom In");
    line(r.center(), vec2(6.0, 0.0), color);
    line(r.center(), vec2(0.0, 6.0), color);
    x += 32.0;
    let (percent_rect, percent_color, own_size) = button(x, 60.0, "actual", "Actual Size");
    x += 60.0;
    let (r, color, turned) = button(x + 4.0, 32.0, "turn", "Rotate");
    // An arc with an arrow head.
    let arc: Vec<Pos2> = (0..=20).map(|i| r.center() + Vec2::angled((-50.0 + 280.0 * i as f32 / 20.0).to_radians()) * 6.5).collect();
    let tip = arc[0];
    p.add(egui::Shape::line(arc, Stroke::new(1.8_f32, color)));
    p.add(egui::Shape::convex_polygon(vec![tip + vec2(3.0, -4.5), tip + vec2(2.5, 3.0), tip + vec2(-4.5, 0.5)], color, Stroke::NONE));
    let (r, color, mirrored) = button(x + 40.0, 32.0, "mirror", "Flip");
    let c = r.center();
    p.vline(c.x, c.y - 7.0..=c.y + 7.0, Stroke::new(1.5_f32, color));
    p.add(egui::Shape::convex_polygon(vec![c + vec2(-3.0, -5.5), c + vec2(-3.0, 5.5), c + vec2(-9.0, 5.5)], color, Stroke::NONE));
    p.add(egui::Shape::closed_line(vec![c + vec2(3.0, -5.5), c + vec2(3.0, 5.5), c + vec2(9.0, 5.5)], Stroke::new(1.3_f32, color)));
    if out {
        look.zoom_at(look.scale / 1.5, Vec2::ZERO);
    } else if closer {
        look.zoom_at(look.scale * 1.5, Vec2::ZERO);
    } else if own_size {
        look.zoom_at(actual, Vec2::ZERO);
    } else if turned {
        turn(look);
    } else if mirrored {
        look.mirrored = !look.mirrored;
    }
    let share = look.scale.ln() / closest.ln().max(0.001);
    let knob = pos2(rail.left() + rail.width() * share.clamp(0.0, 1.0), rail.center().y);
    p.rect_filled(rail, 2.0, press_fill());
    p.rect_filled(rail.with_max_x(knob.x), 2.0, ICON);
    p.circle_filled(knob, if resp.hovered() || resp.dragged() { 7.0 } else { 6.0 }, Color32::WHITE);
    let percent = format!("{}%", (look.scale / actual.max(0.0001) * 100.0).round());
    p.text(percent_rect.center(), egui::Align2::CENTER_CENTER, percent, crate::style::medium(14.0), percent_color);
}

/// One line of text cut to `width` with "…".
pub(super) fn elided(ui: &Ui, text: &str, font: egui::FontId, color: Color32, width: f32) -> std::sync::Arc<egui::Galley> {
    let mut job = egui::text::LayoutJob::simple_singleline(text.to_string(), font, color);
    job.wrap = egui::text::TextWrapping { max_width: width, max_rows: 1, break_anywhere: true, overflow_character: Some('…') };
    ui.fonts(|f| f.layout_job(job))
}

impl RustCord {
    /// The viewer's keys (0, R, H...) aren't typed into the message box under
    /// it. Before the chat sees them; a text field over the viewer (Forward's
    /// search) keeps its own.
    pub fn viewer_keys(&mut self, ctx: &egui::Context) {
        if self.viewer.is_none() {
            return;
        }
        let composer = |ch: Option<discord::model::Id>| ch.map(super::translate_send::composer_id);
        let focused = ctx.memory(|m| m.focused());
        if focused.is_none() || focused == composer(self.current_channel) || focused == composer(self.thread_panel) {
            if let Some(id) = focused {
                ctx.memory_mut(|m| m.surrender_focus(id));
            }
            ctx.input_mut(|i| i.events.retain(|e| !matches!(e, egui::Event::Text(_) | egui::Event::Paste(_))));
        }
    }

    pub fn media_viewer_ui(&mut self, ctx: &egui::Context) {
        let Some(mut viewer) = self.viewer.take() else { return };
        let count = viewer.items.len();
        viewer.index = viewer.index.min(count.saturating_sub(1));
        let v: MediaView = viewer.current().clone();
        let screen = ctx.screen_rect();
        // Discord's 5 × 3 grid, 24 px in from the sides and 36 px from the top
        // and bottom: 40 px rows and columns round the picture, 12 px gaps.
        let grid = Rect::from_min_max(screen.min + vec2(24.0, 36.0), screen.max - vec2(24.0, 36.0));
        let room = Rect::from_min_max(grid.min + vec2(52.0, 52.0), grid.max - vec2(52.0, 52.0));
        let look_id = egui::Id::new("media_viewer_look");
        let more_id = egui::Id::new("media_viewer_more");
        let mut look = ctx.data(|d| d.get_temp::<(String, Look)>(look_id)).filter(|(link, _)| *link == v.link).map_or(Look::default(), |z| z.1);
        let was_zoomed = look.zoomed();
        let mut more: Option<MoreMenu> = ctx.data(|d| d.get_temp(more_id));
        let (esc, back, ahead) = ctx.input(|i| (i.key_pressed(Key::Escape), i.key_pressed(Key::ArrowLeft), i.key_pressed(Key::ArrowRight)));
        let mut close = false;
        let mut go: Option<usize> = None;
        let mut tool: Option<Tool> = None;
        let mut more_button = Rect::NOTHING;
        // The message the pictures are from: its author and time at the top, Forward.
        let source = viewer.from.and_then(|(ch, msg)| self.store.message(ch, msg)).cloned();
        let http = v.link.starts_with("https://") || v.link.starts_with("http://");

        let uri = v
            .video
            .as_deref()
            .and_then(|clip| crate::video::current_frame(ctx, clip, super::animating()))
            .unwrap_or_else(|| super::anim(&v.image));
        let texture = match egui::Image::new(uri.clone()).load_for_size(ctx, room.size()) {
            Ok(egui::load::TexturePoll::Ready { texture }) => Some(texture.size),
            _ => None,
        };
        let natural = texture.or(v.size.map(|(w, h)| vec2(w, h)));
        // (Turned on its side, its width and height swap.)
        let sideways = |size: Vec2, look: &Look| if look.turns % 2 == 1 { size.yx() } else { size };
        // Shrunk to fit, never blown up (a 256 px avatar stays 256 px).
        let fit_now = |look: &Look| natural.map(|n| sideways(n, look)).map(|n| n * (room.width() / n.x).min(room.height() / n.y).min(1.0));
        let fitted = fit_now(&look);
        // One of the picture's own pixels per pixel of the screen.
        let own = v.size.map(|(w, h)| vec2(w, h)).or(natural);
        let actual = match (own.map(|n| sideways(n, &look)), fitted) {
            (Some(own), Some(fitted)) => own.x / ctx.pixels_per_point() / fitted.x.max(1.0),
            _ => 1.0,
        };
        let closest = (actual * ctx.pixels_per_point() * CLOSEST).max(CLOSEST);
        // Zoomed past what the copy in the chat has: the original's detail,
        // once it has arrived (let go again with the viewer).
        let shown_uri = match (texture, fitted) {
            (Some(copy), Some(fitted))
                if v.video.is_none()
                    && http
                    && on_discord(&v.link)
                    && own.is_some_and(|own| own.x > copy.x * 1.05)
                    && fitted.max_elem() * look.scale * ctx.pixels_per_point() > copy.max_elem() * 1.05 =>
            {
                match egui::Image::new(v.link.clone()).load_for_size(ctx, room.size()) {
                    Ok(egui::load::TexturePoll::Ready { .. }) => v.link.clone(),
                    _ => uri.clone(),
                }
            }
            _ => uri.clone(),
        };

        egui::Area::new(egui::Id::new("media_viewer")).order(Order::Tooltip).fixed_pos(screen.min).show(ctx, |ui| {
            let (_, scrim) = ui.allocate_exact_size(screen.size(), Sense::click_and_drag());
            ui.painter().rect_filled(screen, 0.0, Color32::from_black_alpha(235));

            // The picture.
            match fitted {
                Some(fitted) => {
                    let middle = room.center();
                    let from_middle = |p: Pos2| p - middle;
                    // The wheel, two fingers or a pinch zoom where the pointer is.
                    let (wheel, pinch, pointer) = ui.input(|i| (i.smooth_scroll_delta.y, i.zoom_delta(), i.pointer.hover_pos()));
                    let factor = pinch * (wheel * 0.0035).exp();
                    if factor != 1.0 && more.is_none() {
                        look.zoom_at(look.scale * factor, from_middle(pointer.unwrap_or(middle)));
                    }
                    // Dragging moves a zoomed picture; over the whole picture (or
                    // with Shift) it draws a box round the part to zoom in on.
                    let box_id = egui::Id::new("media_viewer_box");
                    let picture = Rect::from_center_size(middle + look.offset, fitted * look.scale);
                    let on_picture = |p: Pos2| picture.contains(p);
                    if scrim.drag_started() {
                        let from = ui.input(|i| i.pointer.press_origin());
                        if let Some(from) = from.filter(|p| on_picture(*p) && (!look.zoomed() || ui.input(|i| i.modifiers.shift))) {
                            ui.data_mut(|d| d.insert_temp(box_id, from));
                        }
                    }
                    let from: Option<Pos2> = ui.data(|d| d.get_temp(box_id));
                    let part = from.zip(ui.input(|i| i.pointer.latest_pos())).map(|(a, b)| Rect::from_two_pos(a, b).intersect(picture));
                    if from.is_none() && scrim.dragged() && look.zoomed() {
                        look.offset += scrim.drag_delta();
                    }
                    if scrim.drag_stopped() {
                        if let Some(part) = part.filter(|r| r.width().min(r.height()) >= BOX_MIN) {
                            look.zoom_to(part.translate(-middle.to_vec2()), room.size());
                        }
                        ui.data_mut(|d| d.remove::<Pos2>(box_id));
                    }
                    if scrim.clicked() {
                        let at = scrim.interact_pointer_pos().unwrap_or(middle);
                        if look.zoomed() {
                            look.fit();
                        } else if on_picture(at) {
                            look.zoom_at(ZOOM, from_middle(at));
                        } else {
                            close = true;
                        }
                    }
                    let size = fitted * look.scale;
                    look.hold(size, screen.size());
                    // (Drawn the way up it came, then turned about its middle.)
                    let upright = sideways(size, &look);
                    let mut image = egui::Image::new(shown_uri.clone());
                    if look.mirrored {
                        image = image.uv(Rect::from_min_max(pos2(1.0, 0.0), pos2(0.0, 1.0)));
                    }
                    if look.turns != 0 {
                        image = image.rotate(f32::from(look.turns) * std::f32::consts::FRAC_PI_2, Vec2::splat(0.5));
                    }
                    image.paint_at(ui, Rect::from_center_size(middle + look.offset, upright));
                    if let Some(part) = part.filter(|_| scrim.dragged()) {
                        // What the box leaves out, darker.
                        let dim = Color32::from_black_alpha(120);
                        for r in [
                            Rect::from_min_max(picture.min, pos2(picture.right(), part.top())),
                            Rect::from_min_max(pos2(picture.left(), part.bottom()), picture.max),
                            Rect::from_min_max(pos2(picture.left(), part.top()), part.left_bottom()),
                            Rect::from_min_max(part.right_top(), pos2(picture.right(), part.bottom())),
                        ] {
                            ui.painter().rect_filled(r, 0.0, dim);
                        }
                        ui.painter().rect_stroke(part, 2.0, Stroke::new(1.5_f32, Color32::WHITE));
                    }
                    let cursor = if scrim.dragged() && from.is_none() && look.zoomed() {
                        CursorIcon::Grabbing
                    } else if from.is_some() {
                        CursorIcon::Crosshair
                    } else if look.zoomed() {
                        CursorIcon::Grab
                    } else if pointer.is_some_and(on_picture) {
                        CursorIcon::ZoomIn
                    } else {
                        CursorIcon::Default
                    };
                    scrim.on_hover_cursor(cursor);
                }
                None => {
                    // A stand-in picture until it arrives.
                    let mut child = ui.new_child(egui::UiBuilder::new().max_rect(Rect::from_center_size(room.center(), vec2(320.0, 240.0))));
                    super::chat_placeholder::block(&mut child, vec2(320.0, 240.0), self.theme.text_normal, 6.0);
                    close |= scrim.clicked();
                }
            }

            // Top left: who sent it, and when (not clickable, like Discord's).
            if let Some(m) = &source {
                let avatar = Rect::from_min_size(grid.min, vec2(40.0, 40.0));
                super::paint_avatar(ui, avatar, Some(super::avatar_uri(&m.author, 80, false)), m.display_name());
                let name = elided(ui, &self.author_name(m), crate::style::medium(16.0), ICON_HOVER, 184.0);
                ui.painter().galley(pos2(avatar.right() + 12.0, grid.top() + 1.0 + (22.0 - name.size().y) / 2.0), name, ICON_HOVER);
                let time = elided(ui, &super::format_timestamp(&m.timestamp), crate::style::medium(12.0), TIME, 184.0);
                ui.painter().galley(pos2(avatar.right() + 12.0, grid.top() + 23.0 + (16.0 - time.size().y) / 2.0), time, TIME);
            }

            // Top right: the toolbar, then Close.
            let mut tools = vec![Tool::ZoomOut, Tool::ZoomIn];
            let forwardable = source.as_ref().is_some_and(|m| !m.meta.deleted && !m.meta.pending && !m.meta.failed);
            if v.file.is_some() && forwardable {
                tools.push(Tool::Forward);
            }
            if v.video.is_none() {
                tools.push(Tool::Save);
            }
            if http {
                tools.push(Tool::Open);
            }
            tools.push(Tool::More);
            let n = tools.len() as f32;
            let bar = Rect::from_min_size(pos2(grid.right() - 52.0 - (n * 32.0 + (n - 1.0) * 4.0 + 8.0), grid.top()), vec2(n * 32.0 + (n - 1.0) * 4.0 + 8.0, 40.0));
            ui.painter().rect_filled(bar, 12.0, SURFACE);
            ui.painter().rect_stroke(bar.shrink(0.5), 11.5, Stroke::new(1.0_f32, border()));
            for (i, &which) in tools.iter().enumerate() {
                let rect = Rect::from_min_size(pos2(bar.left() + 4.0 + i as f32 * 36.0, bar.top() + 4.0), vec2(32.0, 32.0));
                let (glyph, tip) = match which {
                    Tool::ZoomOut => (icon::ZOOM_OUT, "Zoom Out"),
                    Tool::ZoomIn => (icon::ZOOM_IN, "Zoom In"),
                    Tool::Forward => (icon::FORWARD, "Forward"),
                    Tool::Save => (icon::SAVE_MEDIA, "Save Image"),
                    Tool::Open => (icon::WINDOW_LAUNCH, "Open in Browser"),
                    Tool::More => (icon::MORE, "More"),
                };
                let resp = ui.interact(rect, egui::Id::new(("media_viewer_tool", i)), Sense::click()).on_hover_cursor(CursorIcon::PointingHand);
                super::a11y(&resp, egui::WidgetType::Button, crate::i18n::tr(tip));
                let open = which == Tool::More && more.is_some();
                if resp.is_pointer_button_down_on() || open {
                    ui.painter().rect_filled(rect, 8.0, press_fill());
                } else if resp.hovered() {
                    ui.painter().rect_filled(rect, 8.0, hover_fill());
                }
                let color = if resp.hovered() || open { ICON_HOVER } else { ICON };
                super::paint_icon(ui.painter(), Rect::from_center_size(rect.center(), vec2(16.0, 16.0)), glyph, color);
                if which == Tool::More {
                    more_button = rect;
                }
                let resp = resp.on_hover_text(crate::i18n::tr(tip));
                // (Open in Browser asks first about a link RustCord doesn't trust.)
                if which == Tool::Open {
                    if super::leaving::link_clicked(&resp, &v.link) {
                        tool = Some(Tool::Open);
                    }
                } else if resp.clicked() {
                    tool = Some(which);
                }
            }
            let close_rect = Rect::from_min_size(pos2(grid.right() - 40.0, grid.top()), vec2(40.0, 40.0));
            close |= round_button(ui, close_rect, egui::Id::new("media_viewer_close"), icon::CLOSE, "Close").clicked();

            // Under the picture: how close it is, turning and mirroring it.
            if fitted.is_some() {
                let y = grid.bottom() - if count > 1 { 92.0 } else { 40.0 };
                zoom_bar(ui, pos2(grid.center().x, y), &mut look, actual, closest);
            }

            // More than one picture: Previous / Next (going round), and the strip.
            if count > 1 {
                let y = grid.center().y - 20.0;
                if round_button(ui, Rect::from_min_size(pos2(grid.left(), y), vec2(40.0, 40.0)), egui::Id::new("media_viewer_prev"), icon::ARROW_LEFT, "Previous").clicked() {
                    go = Some((viewer.index + count - 1) % count);
                }
                if round_button(ui, Rect::from_min_size(pos2(grid.right() - 40.0, y), vec2(40.0, 40.0)), egui::Id::new("media_viewer_next"), icon::ARROW_RIGHT, "Next").clicked() {
                    go = Some((viewer.index + 1) % count);
                }
                // 40 px thumbnails 2 px apart, 8 px corners at the strip's ends.
                let width = count as f32 * 42.0 - 2.0;
                let left = (grid.center().x - width / 2.0).max(grid.left() + 52.0);
                for (i, item) in viewer.items.iter().enumerate() {
                    let rect = Rect::from_min_size(pos2(left + i as f32 * 42.0, grid.bottom() - 40.0), vec2(40.0, 40.0));
                    let rounding = Rounding {
                        nw: if i == 0 { 8.0 } else { 2.0 },
                        sw: if i == 0 { 8.0 } else { 2.0 },
                        ne: if i + 1 == count { 8.0 } else { 2.0 },
                        se: if i + 1 == count { 8.0 } else { 2.0 },
                    };
                    let resp = ui.interact(rect, egui::Id::new(("media_viewer_thumb", i)), Sense::click()).on_hover_cursor(CursorIcon::PointingHand);
                    let current = i == viewer.index;
                    let label = if current { "Item {pageNumber} of {totalPages} (current)" } else { "Item {pageNumber} of {totalPages}" };
                    super::a11y(&resp, egui::WidgetType::Button, crate::i18n::trf(label, &[("pageNumber", &(i + 1)), ("totalPages", &count)]));
                    ui.painter().rect_filled(rect, rounding, Color32::BLACK);
                    let thumb = item.file.as_ref().map_or(item.image.as_str(), |f| f.thumb.as_str());
                    super::paint_cover(ui, rect, thumb, rounding);
                    if !current {
                        ui.painter().rect_filled(rect, rounding, Color32::from_black_alpha(128));
                    }
                    if resp.clicked() {
                        go = Some(i);
                    }
                }
            }
        });

        // The keys: Escape closes the menu, then zooms out, then closes;
        // the arrows go round the pictures.
        if esc {
            if more.is_some() {
                more = None;
            } else if was_zoomed {
                look.fit();
            } else {
                close = true;
            }
        }
        if count > 1 && more.is_none() {
            if back {
                go = Some((viewer.index + count - 1) % count);
            } else if ahead {
                go = Some((viewer.index + 1) % count);
            }
        }

        // + and - zoom, 0 shows all of it, 1 its own size; R turns it, H mirrors it.
        let key = |k: Key| ctx.input(|i| i.key_pressed(k) && !i.modifiers.command && !i.modifiers.alt);
        if key(Key::Plus) || key(Key::Equals) {
            look.zoom_at(look.scale * 1.25, Vec2::ZERO);
        } else if key(Key::Minus) {
            look.zoom_at(look.scale / 1.25, Vec2::ZERO);
        } else if key(Key::Num0) {
            look.fit();
        } else if key(Key::Num1) {
            look.zoom_at(actual, Vec2::ZERO);
        } else if key(Key::R) {
            turn(&mut look);
        } else if key(Key::H) {
            look.mirrored = !look.mirrored;
        }

        match tool {
            Some(Tool::ZoomOut) => look.zoom_at(look.scale / ZOOM, Vec2::ZERO),
            Some(Tool::ZoomIn) => look.zoom_at(look.scale * ZOOM, Vec2::ZERO),
            Some(Tool::Forward) => {
                if let (Some((ch, msg)), Some(file)) = (viewer.from, &v.file) {
                    self.start_forward_attachment(ch, msg, file.id);
                    close = true;
                }
            }
            Some(Tool::Save) => crate::media_copy::request(&v.image, crate::media_copy::Kind::Save),
            Some(Tool::Open) => ctx.open_url(egui::OpenUrl::new_tab(&v.link)),
            Some(Tool::More) => {
                more = match more {
                    Some(_) => None,
                    // 18 px under the button (kept on screen by the menu).
                    None => Some((pos2(more_button.left(), more_button.bottom() + 18.0), ctx.cumulative_pass_nr())),
                };
            }
            None => {}
        }

        // The More menu: Copy Image, Copy Media Link, View Details › and,
        // with Developer Mode, Copy Attachment ID.
        if let Some((at, opened)) = more {
            let file = v.file.as_ref();
            let mut rows: Vec<Row<MoreAct>> = Vec::new();
            if v.video.is_none() {
                rows.push(item(Some(icon::COPY), "Copy Image", MoreAct::CopyImage));
            }
            if http {
                rows.push(item(Some(icon::LINK), "Copy Media Link", MoreAct::CopyLink));
            }
            if let Some(f) = file {
                let detail = |label: &str, value: String, which: u8| Row::Item { glyph: None, label: label.into(), sub: Some(value), act: MoreAct::CopyDetail(which), danger: false, enabled: true };
                let (w, h) = v.size.unwrap_or_default();
                let size = crate::i18n::trf("{width}x{height} ({fileSize})", &[("width", &(w as u32)), ("height", &(h as u32)), ("fileSize", &details_size(f.bytes))]);
                let mut details = vec![detail("Filename", f.name.clone(), 0), detail("Size", size, 1)];
                if let Some(alt) = &f.alt {
                    details.push(detail("Description (Alt Text)", alt.clone(), 2));
                }
                rows.push(Row::Sub { glyph: None, label: "View Details".into(), sub: None, rows: details });
            }
            let id = file.map(|f| f.id.0).or_else(|| attachment_id(&v.link));
            if id.is_some() && self.developer_mode() {
                rows.push(item(Some(icon::ID), "Copy Attachment ID", MoreAct::CopyId));
            }
            let mut picked = None;
            let mut rects = vec![more_button];
            MIDNIGHT.with(|t| draw_menu_at(ctx, t, more_id.with("menu"), at, &rows, 0, &mut picked, &mut rects, Order::Tooltip));
            let outside = ctx.cumulative_pass_nr() > opened + 1
                && ctx.input(|i| i.pointer.any_pressed() && i.pointer.interact_pos().is_some_and(|p| !rects.iter().any(|r| r.contains(p))));
            if picked.is_some() || outside {
                more = None;
            }
            match picked {
                Some(MoreAct::CopyImage) => crate::media_copy::request(&v.image, crate::media_copy::Kind::Copy),
                Some(MoreAct::CopyLink) => {
                    ctx.copy_text(v.link.clone());
                    self.toast_success(crate::i18n::tr("Link Copied!"));
                }
                Some(MoreAct::CopyDetail(which)) => {
                    let value = rows.iter().find_map(|r| match r {
                        Row::Sub { rows, .. } => rows.iter().find_map(|r| match r {
                            Row::Item { sub, act: MoreAct::CopyDetail(w), .. } if *w == which => sub.clone(),
                            _ => None,
                        }),
                        _ => None,
                    });
                    if let Some(value) = value {
                        ctx.copy_text(value);
                        self.toast_success(crate::i18n::tr("Copied to clipboard."));
                    }
                }
                Some(MoreAct::CopyId) => {
                    if let Some(id) = id {
                        ctx.copy_text(id.to_string());
                    }
                }
                None => {}
            }
        }

        if let Some(i) = go {
            viewer.index = i;
            look = Look::default();
            more = None;
        }
        let link = viewer.current().link.clone();
        ctx.data_mut(|d| {
            d.insert_temp(look_id, (link, look));
            match more {
                Some(m) if !close => d.insert_temp(more_id, m),
                _ => d.remove::<MoreMenu>(more_id),
            }
        });
        if !close {
            self.viewer = Some(viewer);
        }
    }
}

/// egui drew a flipped picture as a white box (the fix is in `crates/vendor/epaint`).
#[test]
fn a_flipped_picture_keeps_its_texture() {
    use egui::epaint::{Mesh, RectShape, TessellationOptions, Tessellator, TextureId};
    let picture = TextureId::User(7);
    for rounding in [0.0, 8.0] {
        let shape = RectShape {
            fill_texture_id: picture,
            uv: Rect::from_min_max(pos2(1.0, 0.0), pos2(0.0, 1.0)),
            ..RectShape::filled(Rect::from_min_size(pos2(10.0, 10.0), vec2(100.0, 50.0)), rounding, Color32::WHITE)
        };
        let mut mesh = Mesh::default();
        Tessellator::new(1.0, TessellationOptions::default(), [1, 1], vec![]).tessellate_rect(&shape, &mut mesh);
        assert_eq!(mesh.texture_id, picture);
        let left = mesh.vertices.iter().min_by(|a, b| a.pos.x.total_cmp(&b.pos.x)).unwrap();
        assert!(left.uv.x > 0.9, "{left:?}");
    }
}
