//! RustCord's scroll areas: egui's, scrolled the way Discord's are.
//!
//! egui lets any mouse button drag a list's content along, and lets it glide
//! on after a quick flick. That is meant for touch screens; with a mouse it
//! made a click on a list (with the slightest move) start it scrolling.
//! Discord scrolls with the wheel, the scrollbar, the keyboard and fingers,
//! so a drag scrolls here only while the input is a touch screen's.
//!
//! Every scroll area is made here (clippy.toml disallows egui's own
//! constructors elsewhere).

#![allow(clippy::disallowed_methods)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use eframe::egui::{vec2, Context, Event, Modifiers, MouseWheelUnit, RawInput, ScrollArea, TouchPhase, Vec2, ViewportId};

/// The last pointer input came from a touch screen.
static TOUCH: AtomicBool = AtomicBool::new(false);
/// A frame's pointer input, held back for the next frame (see `note_input`).
static HELD: Mutex<Vec<Event>> = Mutex::new(Vec::new());

/// Whether a frame's events are a touch screen's (`Some(true)`), the mouse's
/// (`Some(false)`), or neither. (egui-winit sends a touch as touch events
/// plus a pretend mouse in the same frame.)
fn mode(events: &[Event]) -> Option<bool> {
    let mut mode = None;
    for e in events {
        match e {
            Event::Touch { .. } => return Some(true),
            Event::PointerMoved(_) | Event::PointerButton { .. } | Event::MouseWheel { .. } => mode = Some(false),
            _ => {}
        }
    }
    mode
}

fn is_pointer(e: &Event) -> bool {
    matches!(e, Event::Touch { .. } | Event::PointerMoved(_) | Event::PointerButton { .. } | Event::PointerGone | Event::MouseWheel { .. })
}

/// From the raw input hook, before the frame: a frame with touches switches
/// dragging on; one with mouse input and no touch switches it off. It stays
/// as it was in between, so a flicked list glides on after the finger lifts.
///
/// egui decides what a press drags from the widgets of the frame before, and
/// a list only offers its content for dragging while dragging is on. So when
/// a press comes with the switch, that frame's pointer input waits for the
/// next one: the first swipe after using the mouse scrolls too.
pub fn note_input(ctx: &Context, raw: &mut RawInput) {
    let mut held = std::mem::take(&mut *HELD.lock().unwrap_or_else(|e| e.into_inner()));
    if !held.is_empty() {
        held.append(&mut raw.events);
        raw.events = held;
    }
    let was = touch();
    let now = mode(&raw.events).unwrap_or(was);
    TOUCH.store(now, Ordering::Relaxed);
    let press = raw.events.iter().any(|e| matches!(e, Event::PointerButton { pressed: true, .. } | Event::Touch { phase: TouchPhase::Start, .. }));
    if now != was && press {
        let (pointer, rest): (Vec<Event>, Vec<Event>) = std::mem::take(&mut raw.events).into_iter().partition(is_pointer);
        raw.events = rest;
        *HELD.lock().unwrap_or_else(|e| e.into_inner()) = pointer;
        ctx.request_repaint();
    }
}

fn touch() -> bool {
    TOUCH.load(Ordering::Relaxed)
}

/// egui takes a scroll shorter than this (points) as it is, and spreads a
/// longer one over the next tenth of a second or more.
const DIRECT: f32 = 7.9;
/// The time a wheel notch takes to get 90% of the way (seconds). (egui's own
/// is 0.1, which trails behind a wheel that keeps turning.)
const GLIDE: f32 = 0.05;

/// What is left of the wheel's last notches.
struct Glide {
    window: ViewportId,
    left: Vec2,
    modifiers: Modifiers,
    /// The time of the last frame that took some of it (`None`: none yet).
    at: Option<f64>,
}

static GLIDING: Mutex<Option<Glide>> = Mutex::new(None);

/// `delta` as scrolls egui applies at once.
fn direct(delta: Vec2, modifiers: Modifiers) -> impl Iterator<Item = Event> {
    // (A list isn't thousands of screens away: a wild number stays a short loop.)
    let pieces = (delta.length() / DIRECT).ceil().clamp(1.0, 4096.0);
    std::iter::repeat_n(Event::MouseWheel { unit: MouseWheelUnit::Point, delta: delta / pieces, modifiers }, pieces as usize)
}

/// How much of a glide is taken by a frame `dt` seconds after the last.
fn taken(dt: f32) -> f32 {
    1.0 - 0.1_f32.powf(dt / GLIDE)
}

/// From the raw input hook, last of all: a trackpad moves a list exactly as
/// far as the fingers did, in the same frame, however fast they are (egui
/// smooths everything but the slowest swipes, so the list lagged behind them);
/// a wheel's notches glide, briefly. Ctrl / Cmd + wheel, a zoom, stays egui's.
pub fn quicken(ctx: &Context, raw: &mut RawInput) {
    let mut gliding = GLIDING.lock().unwrap_or_else(|e| e.into_inner());
    if gliding.is_none() && !raw.events.iter().any(|e| matches!(e, Event::MouseWheel { .. })) {
        return;
    }
    let notch = ctx.options(|o| o.line_scroll_speed);
    let window = raw.viewport_id;
    let mut events = Vec::with_capacity(raw.events.len());
    for event in std::mem::take(&mut raw.events) {
        match event {
            Event::MouseWheel { unit, delta, modifiers } if !(modifiers.ctrl || modifiers.command || modifiers.mac_cmd) => match unit {
                MouseWheelUnit::Point => events.extend(direct(delta, modifiers)),
                MouseWheelUnit::Line => {
                    let g = match gliding.take() {
                        Some(g) if g.window == window => g,
                        _ => Glide { window, left: Vec2::ZERO, modifiers, at: None },
                    };
                    let delta = delta * notch;
                    // Turned the other way: what was left of the old way is dropped.
                    let keep = |left: f32, new: f32| if left * new < 0.0 { new } else { left + new };
                    *gliding = Some(Glide { left: vec2(keep(g.left.x, delta.x), keep(g.left.y, delta.y)), modifiers, ..g });
                }
                MouseWheelUnit::Page => events.push(Event::MouseWheel { unit, delta, modifiers }),
            },
            other => events.push(other),
        }
    }
    raw.events = events;
    let Some(g) = gliding.as_mut().filter(|g| g.window == window) else { return };
    let now = raw.time.unwrap_or_default();
    let dt = g.at.map_or(raw.predicted_dt, |at| (now - at) as f32).clamp(0.001, 0.1);
    g.at = Some(now);
    let mut step = g.left * taken(dt);
    if (g.left - step).length() < 0.5 {
        step = g.left;
    }
    g.left -= step;
    raw.events.extend(direct(step, g.modifiers));
    if g.left == Vec2::ZERO {
        *gliding = None;
    } else {
        ctx.request_repaint();
    }
}

/// A list that scrolls up and down.
pub fn vertical() -> ScrollArea {
    ScrollArea::vertical().drag_to_scroll(touch())
}

/// A row that scrolls sideways.
pub fn horizontal() -> ScrollArea {
    ScrollArea::horizontal().drag_to_scroll(touch())
}

/// Something that scrolls both ways.
pub fn both() -> ScrollArea {
    ScrollArea::both().drag_to_scroll(touch())
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::{pos2, Modifiers, PointerButton, TouchDeviceId, TouchId, TouchPhase};

    fn wheel(unit: MouseWheelUnit, y: f32, modifiers: Modifiers) -> Event {
        Event::MouseWheel { unit, delta: vec2(0.0, y), modifiers }
    }

    /// How far a frame's events scroll, all of it applied by egui at once.
    fn scrolled(events: &[Event]) -> f32 {
        events
            .iter()
            .map(|e| match e {
                Event::MouseWheel { unit: MouseWheelUnit::Point, delta, .. } => {
                    assert!(delta.length() < 8.0);
                    delta.y
                }
                other => panic!("{other:?}"),
            })
            .sum()
    }

    #[test]
    fn a_swipe_is_applied_at_once_and_a_notch_glides_briefly() {
        let ctx = Context::default();
        let frame = |time: f64, events: Vec<Event>| {
            let mut raw = RawInput { time: Some(time), predicted_dt: 1.0 / 60.0, events, ..Default::default() };
            quicken(&ctx, &mut raw);
            raw.events
        };
        assert!((scrolled(&frame(0.0, vec![wheel(MouseWheelUnit::Point, -300.0, Modifiers::NONE)])) + 300.0).abs() < 0.01);
        assert!(frame(0.01, vec![]).is_empty());
        // Zooming is left alone.
        let zoom = wheel(MouseWheelUnit::Line, 1.0, Modifiers::COMMAND);
        assert_eq!(frame(0.02, vec![zoom.clone()]), vec![zoom]);
        let notch = ctx.options(|o| o.line_scroll_speed);
        let first = scrolled(&frame(1.0, vec![wheel(MouseWheelUnit::Line, 3.0, Modifiers::NONE)]));
        assert!(first > notch, "{first} of {}", notch * 3.0);
        let mut total = first;
        for i in 1..=9 {
            total += scrolled(&frame(1.0 + i as f64 / 60.0, vec![]));
        }
        assert!((total - notch * 3.0).abs() < 0.01, "{total}");
        assert!(frame(2.0, vec![]).is_empty());
        // The other way: at once.
        frame(3.0, vec![wheel(MouseWheelUnit::Line, 5.0, Modifiers::NONE)]);
        assert!(scrolled(&frame(3.016, vec![wheel(MouseWheelUnit::Line, -1.0, Modifiers::NONE)])) < 0.0);
    }

    /// One frame's input; what is left of it for egui.
    fn frame(events: Vec<Event>) -> Vec<Event> {
        let mut raw = RawInput { events, ..Default::default() };
        note_input(&Context::default(), &mut raw);
        raw.events
    }

    #[test]
    fn only_a_touch_screen_drags_lists() {
        let at = pos2(10.0, 10.0);
        let click = Event::PointerButton { pos: at, button: PointerButton::Primary, pressed: true, modifiers: Modifiers::NONE };
        frame(vec![click.clone()]);
        assert!(!touch());
        let finger = Event::Touch { device_id: TouchDeviceId(1), id: TouchId(1), phase: TouchPhase::Start, pos: at, force: None };
        // (With the pretend mouse egui-winit adds.) The first touch after the
        // mouse waits a frame, so the lists can offer themselves for dragging.
        let key = Event::Text("a".into());
        assert_eq!(frame(vec![finger.clone(), Event::PointerMoved(at), click.clone(), key.clone()]), vec![key]);
        assert!(touch());
        // Nothing new: the held touch comes now, ahead of anything else.
        assert_eq!(frame(vec![]), vec![finger, Event::PointerMoved(at), click.clone()]);
        assert!(touch());
        // A flicked list glides on.
        assert!(frame(vec![]).is_empty());
        assert!(touch());
        // Moving the mouse switches back (no press: nothing waits).
        assert_eq!(frame(vec![Event::PointerMoved(pos2(20.0, 20.0))]).len(), 1);
        assert!(!touch());
    }
}
