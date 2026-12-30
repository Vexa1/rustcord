//! One application's window as a stream's picture, on macOS versions without ScreenCaptureKit
//! (from 10.15).
//!
//! While nothing covers the window, its part of the screen is captured the way a whole screen
//! is: by the window server, in the graphics card's memory, at the full rate. While something
//! does (or the window moves, or is on another desktop), macOS is asked for a picture of that
//! window alone, which takes the processor's help but never shows what is in front of it.
use crate::cf::{constant, symbol, Owned, Ref};
use crate::screen::{self, Rect};
use crate::PixelBuffer;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, OnceLock};
use std::time::{Duration, Instant};

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFArrayGetCount(array: Ref) -> isize;
    fn CFArrayGetValueAtIndex(array: Ref, index: isize) -> Ref;
    fn CFDictionaryGetValue(dictionary: Ref, key: Ref) -> Ref;
    fn CFNumberGetValue(number: Ref, kind: isize, value: *mut c_void) -> u8;
    fn CFStringGetCString(string: Ref, buffer: *mut u8, size: isize, encoding: u32) -> u8;
    fn CFDataGetBytePtr(data: Ref) -> *const u8;
    fn CFDataGetLength(data: Ref) -> isize;
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGWindowListCopyWindowInfo(option: u32, window: u32) -> Ref;
    fn CGRectMakeWithDictionaryRepresentation(dictionary: Ref, rect: *mut Rect) -> bool;
    fn CGImageGetWidth(image: Ref) -> usize;
    fn CGImageGetHeight(image: Ref) -> usize;
    fn CGImageGetBytesPerRow(image: Ref) -> usize;
    fn CGImageGetBitsPerPixel(image: Ref) -> usize;
    fn CGImageGetDataProvider(image: Ref) -> Ref;
    fn CGDataProviderCopyData(provider: Ref) -> Ref;
}

const EVERY: u32 = 0;
const ABOVE: u32 = 1 << 1;
const INCLUDING: u32 = 1 << 3;
const NO_DESKTOP: u32 = 1 << 4;

/// Smaller ones (in points) are tooltips, status items and the like.
const LEAST: f64 = 80.0;
/// A window that closed may be followed by the same application's next one (a game going
/// full screen): so long that is waited for.
const NEXT_WINDOW: Duration = Duration::from_secs(3);
/// How long a window has to stand still, with nothing before it, to be taken from the screen.
const STEADY: Duration = Duration::from_millis(300);
/// How often what is taken from the screen is held against the window's own picture.
const CHECK: Duration = Duration::from_secs(1);
/// Asking macOS for the window's picture costs the processor's time, so at most this often.
const ALONE_RATE: u32 = 30;

struct Keys {
    number: usize,
    pid: usize,
    layer: usize,
    alpha: usize,
    bounds: usize,
    owner: usize,
    name: usize,
    onscreen: usize,
    sharing: usize,
}

fn keys() -> Option<&'static Keys> {
    static KEYS: OnceLock<Option<Keys>> = OnceLock::new();
    KEYS.get_or_init(|| {
        let key = |name| constant(name).map(|key| key as usize);
        Some(Keys {
            number: key(c"kCGWindowNumber")?,
            pid: key(c"kCGWindowOwnerPID")?,
            layer: key(c"kCGWindowLayer")?,
            alpha: key(c"kCGWindowAlpha")?,
            bounds: key(c"kCGWindowBounds")?,
            owner: key(c"kCGWindowOwnerName")?,
            name: key(c"kCGWindowName")?,
            onscreen: key(c"kCGWindowIsOnscreen")?,
            sharing: key(c"kCGWindowSharingState")?,
        })
    })
    .as_ref()
}

/// What the window server says about one window.
#[derive(Clone, Debug, PartialEq)]
struct Entry {
    id: u32,
    pid: i32,
    layer: i32,
    visible: bool,
    onscreen: bool,
    shareable: bool,
    /// In points, from the main screen's top left corner.
    bounds: Rect,
    owner: String,
    title: String,
}

/// # Safety
/// `value` must be null or a live `CFNumber`.
unsafe fn number(value: Ref) -> Option<f64> {
    const FLOAT64: isize = 6;
    let mut out = 0f64;
    // SAFETY: the caller's number, written into a variable of the type asked for.
    (!value.is_null() && unsafe { CFNumberGetValue(value, FLOAT64, (&raw mut out).cast()) } != 0).then_some(out)
}

/// # Safety
/// `value` must be null or a live `CFString`.
unsafe fn text(value: Ref) -> String {
    const UTF8: u32 = 0x0800_0100;
    let mut buffer = [0u8; 1024];
    // SAFETY: the caller's string, written into a buffer of the size given.
    if value.is_null() || unsafe { CFStringGetCString(value, buffer.as_mut_ptr(), buffer.len() as isize, UTF8) } == 0 {
        return String::new();
    }
    let end = buffer.iter().position(|&byte| byte == 0).unwrap_or(0);
    String::from_utf8_lossy(&buffer[..end]).into_owned()
}

/// The windows `option` asks for, front to back.
fn list(option: u32, window: u32) -> Vec<Entry> {
    let Some(keys) = keys() else { return Vec::new() };
    // SAFETY: the array (or null) is owned and released here; its entries are dictionaries
    // whose values have the types CGWindow.h gives them, borrowed while it lives.
    unsafe {
        let windows = Owned(CGWindowListCopyWindowInfo(option, window));
        if windows.0.is_null() {
            return Vec::new();
        }
        (0..CFArrayGetCount(windows.0))
            .filter_map(|index| {
                let entry = CFArrayGetValueAtIndex(windows.0, index);
                let get = |key: usize| CFDictionaryGetValue(entry, key as Ref);
                let mut bounds = Rect::default();
                let area = get(keys.bounds);
                if area.is_null() || !CGRectMakeWithDictionaryRepresentation(area, &mut bounds) {
                    return None;
                }
                let onscreen = get(keys.onscreen);
                Some(Entry {
                    id: number(get(keys.number))? as u32,
                    pid: number(get(keys.pid))? as i32,
                    layer: number(get(keys.layer)).unwrap_or(0.0) as i32,
                    visible: number(get(keys.alpha)).unwrap_or(1.0) > 0.0,
                    onscreen: !onscreen.is_null() && crate::cf::CFBooleanGetValue(onscreen) != 0,
                    shareable: number(get(keys.sharing)).is_none_or(|sharing| sharing != 0.0),
                    bounds,
                    owner: text(get(keys.owner)),
                    title: text(get(keys.name)),
                })
            })
            .collect()
    }
}

fn entry(id: u32) -> Option<Entry> {
    list(INCLUDING, id).into_iter().find(|entry| entry.id == id)
}

impl Entry {
    /// A window someone would pick: an application's own, of a decent size.
    fn pickable(&self, me: i32) -> bool {
        const SYSTEM: [&str; 8] = ["Window Server", "Dock", "loginwindow", "SystemUIServer", "Notification Center", "NotificationCenter", "Control Center", "Spotlight"];
        self.pid != me
            && self.layer == 0
            && self.visible
            && self.shareable
            && self.bounds.width >= LEAST
            && self.bounds.height >= LEAST
            && !self.owner.is_empty()
            && !SYSTEM.contains(&self.owner.as_str())
            // (On another desktop or minimised; without a name it is nothing one ever sees.)
            && (self.onscreen || !self.title.is_empty())
    }

    /// Whether this one, in front of `window`, hides or tints part of it.
    fn covers(&self, window: &Entry) -> bool {
        // The Dock's window is as big as the screen, whatever of it can be seen; the pointer
        // is the window server's. An application's own menus belong to it.
        let harmless = (self.owner == "Dock" && self.layer == 20) || self.owner == "Window Server" || (self.pid == window.pid && self.layer > 0);
        !harmless && self.visible && self.bounds.meets(&window.bounds)
    }
}

/// A window that can be shared.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Window {
    pub id: u32,
    pub application: String,
    pub title: String,
}

/// The applications' windows, front to back; those not in sight now (minimised, or on another
/// desktop) after the others.
pub fn windows() -> Vec<Window> {
    let me = std::process::id() as i32;
    let mut entries: Vec<Entry> = list(EVERY | NO_DESKTOP, 0).into_iter().filter(|entry| entry.pickable(me)).collect();
    entries.sort_by_key(|entry| !entry.onscreen);
    entries.into_iter().map(|entry| Window { id: entry.id, application: entry.owner, title: entry.title }).collect()
}

/// A window's size in pixels.
pub fn size(id: u32) -> Option<(u32, u32)> {
    let bounds = entry(id)?.bounds;
    let scale = place(&bounds).map_or(1.0, |place| place.scale);
    let side = |points: f64| (points * scale).round() as u32;
    (bounds.width >= 1.0 && bounds.height >= 1.0).then(|| (side(bounds.width), side(bounds.height)))
}

/// The process a window belongs to.
pub fn owner(id: u32) -> Option<i32> {
    entry(id).map(|entry| entry.pid)
}

/// Where on which screen something is.
struct Place {
    display: u32,
    /// Pixels a point has there.
    scale: f64,
    /// The screen's own top left corner.
    x: f64,
    y: f64,
    /// All of it is on that screen.
    whole: bool,
}

fn place(bounds: &Rect) -> Option<Place> {
    screen::displays()
        .into_iter()
        .filter_map(|display| {
            let area = screen::bounds(display.id);
            let shared = area.common(bounds)?;
            Some((shared.width * shared.height, display, area))
        })
        .max_by(|a, b| a.0.total_cmp(&b.0))
        .map(|(_, display, area)| Place {
            display: display.id,
            scale: f64::from(display.width) / area.width.max(1.0),
            x: area.x,
            y: area.y,
            whole: area.contains(bounds),
        })
}

/// A picture the processor can read: blue, green, red and a byte left alone.
pub struct Pixels {
    pub width: usize,
    pub height: usize,
    pub stride: usize,
    pub data: Vec<u8>,
}

/// A picture of the window alone, whatever is in front of it.
pub fn picture(id: u32) -> Option<Pixels> {
    const IGNORE_FRAMING: u32 = 1;
    const OPAQUE: u32 = 1 << 1;
    /// CGRectNull: the window's own bounds.
    const WHOLE: Rect = Rect { x: f64::INFINITY, y: f64::INFINITY, width: 0.0, height: 0.0 };
    type Create = unsafe extern "C" fn(Rect, u32, u32, u32) -> Ref;
    let create = symbol(c"CGWindowListCreateImage")?;
    // SAFETY: the function as CGWindow.h declares it; the image and its data are owned and
    // released here, and only as many bytes are read as the data has.
    unsafe {
        let create = std::mem::transmute::<*mut c_void, Create>(create);
        let image = Owned(create(WHOLE, INCLUDING, id, IGNORE_FRAMING | OPAQUE));
        if image.0.is_null() || CGImageGetBitsPerPixel(image.0) != 32 {
            return None;
        }
        let (width, height, stride) = (CGImageGetWidth(image.0), CGImageGetHeight(image.0), CGImageGetBytesPerRow(image.0));
        let provider = CGImageGetDataProvider(image.0);
        if width < 2 || height < 2 || provider.is_null() {
            return None;
        }
        let data = Owned(CGDataProviderCopyData(provider));
        if data.0.is_null() {
            return None;
        }
        let length = usize::try_from(CFDataGetLength(data.0)).ok()?;
        let needed = stride.checked_mul(height)?;
        if stride < width * 4 || length < needed {
            return None;
        }
        Some(Pixels { width, height, stride, data: std::slice::from_raw_parts(CFDataGetBytePtr(data.0), needed).to_vec() })
    }
}

/// How bright a picture is in each of 16 × 9 fields, `at` giving the brightness (16 to 235)
/// at a place between 0 and 1 each way.
fn fields(at: impl Fn(f64, f64) -> u8) -> Vec<u8> {
    const SAMPLES: usize = 8;
    let place = |field: usize, sample: usize, fields: usize| (field as f64 + (sample as f64 + 0.5) / SAMPLES as f64) / fields as f64;
    (0..16 * 9)
        .map(|field| {
            let sum: u32 = (0..SAMPLES * SAMPLES).map(|s| u32::from(at(place(field % 16, s % SAMPLES, 16), place(field / 16, s / SAMPLES, 9)))).sum();
            (sum / (SAMPLES * SAMPLES) as u32) as u8
        })
        .collect()
}

impl Pixels {
    fn fields(&self) -> Vec<u8> {
        fields(|x, y| {
            let at = ((y * self.height as f64) as usize).min(self.height - 1) * self.stride + ((x * self.width as f64) as usize).min(self.width - 1) * 4;
            let [b, g, r] = [0, 1, 2].map(|c| u32::from(self.data[at + c]));
            (16 + (66 * r + 129 * g + 25 * b) / 256) as u8
        })
    }

    /// A number that changes with the picture.
    fn sum(&self) -> u64 {
        let words = self.data.chunks_exact(8).map(|word| u64::from_le_bytes(word.try_into().unwrap_or_default()));
        words.fold(self.width as u64, |sum, word| (sum.rotate_left(5) ^ word).wrapping_mul(0x517c_c1b7_2722_0a95))
    }
}

/// The same of a picture `width` × `height` went into, with bars beside it or above.
fn surface_fields(picture: &PixelBuffer, (width, height): (f64, f64)) -> Option<Vec<u8>> {
    picture
        .read(|planes| {
            let (w, h) = (planes.width as f64, planes.height as f64);
            let scale = (w / width).min(h / height);
            let (inner_w, inner_h) = (width * scale, height * scale);
            let (left, top) = ((w - inner_w) / 2.0, (h - inner_h) / 2.0);
            fields(|x, y| {
                let (column, row) = ((left + x * inner_w) as usize, (top + y * inner_h) as usize);
                planes.first[row.min(planes.height - 1) * planes.first_stride + column.min(planes.width - 1)]
            })
        })
        .ok()
}

/// Whether two pictures show the same, give or take what moved between them.
fn alike(a: &[u8], b: &[u8]) -> bool {
    /// How far a field may be off on average, of 219.
    const OFF: usize = 12;
    a.len() == b.len() && a.iter().zip(b).map(|(a, b)| usize::from(a.abs_diff(*b))).sum::<usize>() <= OFF * a.len()
}

pub enum Shot {
    Surface(PixelBuffer),
    Pixels(Pixels),
}

#[derive(Clone, Copy, Debug)]
pub struct Config {
    pub window: u32,
    /// The pictures' size: the window is scaled into it.
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub cursor: bool,
}

/// A window being captured, until dropped.
pub struct Capture {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Capture {
    /// Every new picture goes to `picture`, on a thread of the capture's own; `closed` is
    /// called once the window is gone and its application has no other.
    pub fn start(config: Config, picture: impl Fn(Shot) + Send + 'static, closed: impl Fn() + Send + 'static) -> Result<Self, &'static str> {
        if !screen::allowed() {
            return Err(screen::DENIED);
        }
        let window = entry(config.window).ok_or("That window is no longer open")?;
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let thread = std::thread::Builder::new()
            .name("rustcord-window".into())
            .spawn(move || {
                if !(Follower { config, window, unit: None }).run(&stopped, &picture) {
                    closed();
                }
            })
            .map_err(|_| "The window could not be captured")?;
        Ok(Self { stop, thread: Some(thread) })
    }
}

/// The window's part of a screen, while it is captured.
struct Direct {
    pictures: mpsc::Receiver<PixelBuffer>,
    /// Where the window has to be for it.
    bounds: Rect,
    started: Instant,
    /// When it last showed what the window shows.
    checked: Option<Instant>,
    /// The last picture sent, and when it was last held against the window or replaced.
    sent: Option<(PixelBuffer, Instant)>,
    failed: u32,
    _capture: screen::Capture,
}

struct Follower {
    config: Config,
    window: Entry,
    /// What a screen's part is given in, once known: 1 for points, else pixels a point. (No
    /// documentation says, and on a Retina screen it matters.)
    unit: Option<f64>,
}

impl Follower {
    /// The window as it is now, and whether all of it can be seen.
    fn look(&self) -> Option<(Entry, bool)> {
        let id = self.window.id;
        let mut front = list(ABOVE | INCLUDING, id);
        match front.iter().position(|entry| entry.id == id) {
            Some(place) => {
                let window = front.swap_remove(place);
                let seen = window.onscreen && !front.iter().any(|entry| entry.covers(&window));
                Some((window, seen))
            }
            None => entry(id).map(|window| (window, false)),
        }
    }

    /// The largest window the same application has in sight.
    fn next_window(&self) -> Option<Entry> {
        let me = std::process::id() as i32;
        list(EVERY | NO_DESKTOP, 0)
            .into_iter()
            .filter(|entry| entry.pid == self.window.pid && entry.onscreen && entry.pickable(me))
            .max_by(|a, b| (a.bounds.width * a.bounds.height).total_cmp(&(b.bounds.width * b.bounds.height)))
    }

    fn direct(&self, bounds: Rect, unit: f64) -> Option<Direct> {
        let place = place(&bounds).filter(|place| place.whole)?;
        let part = Rect { x: (bounds.x - place.x) * unit, y: (bounds.y - place.y) * unit, width: bounds.width * unit, height: bounds.height * unit };
        let config = screen::Config {
            display: place.display,
            part: Some(part),
            width: self.config.width,
            height: self.config.height,
            fps: self.config.fps,
            cursor: self.config.cursor,
        };
        // (Two under way are enough here: more would keep the capture from drawing.)
        let (send, pictures) = mpsc::sync_channel(2);
        let capture = screen::Capture::start(config, move |picture| drop(send.try_send(picture)), || {}).ok()?;
        Some(Direct { pictures, bounds, started: Instant::now(), checked: None, sent: None, failed: 0, _capture: capture })
    }

    /// Until told to stop (`true`) or the window is gone for good.
    fn run(mut self, stop: &AtomicBool, picture: &impl Fn(Shot)) -> bool {
        let mut direct: Option<Direct> = None;
        // Since when it is where it is, all in sight.
        let mut steady: Option<(Rect, Instant)> = None;
        let mut gone: Option<Instant> = None;
        // When the screen's part may be tried again, and how long to wait after that.
        let (mut again, mut patience) = (Instant::now(), Duration::from_secs(2));
        let mut due = Instant::now();
        let mut last = None;
        while !stop.load(Ordering::Acquire) {
            let Some((window, seen)) = self.look() else {
                direct = None;
                let since = *gone.get_or_insert_with(Instant::now);
                if let Some(next) = self.next_window() {
                    self.window = next;
                    gone = None;
                } else if since.elapsed() >= NEXT_WINDOW {
                    return false;
                } else {
                    std::thread::sleep(Duration::from_millis(100));
                }
                continue;
            };
            gone = None;
            self.window = window;
            let bounds = self.window.bounds;
            let now = Instant::now();
            steady = seen.then(|| steady.filter(|(at, _)| *at == bounds).unwrap_or((bounds, now)));
            if let Some(part) = &mut direct {
                if !seen || part.bounds != bounds {
                    direct = None;
                    continue;
                }
                let first = match part.pictures.recv_timeout(Duration::from_millis(50)) {
                    Ok(first) => first,
                    // A window that stands still brings no pictures; neither does a capture
                    // that died, which macOS doesn't always tell.
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        let started = part.started;
                        let quiet = part.sent.as_ref().map_or(started, |(_, at)| *at).elapsed();
                        if quiet >= CHECK {
                            let shown = part.sent.as_ref().and_then(|(sent, _)| surface_fields(sent, (bounds.width, bounds.height)));
                            if picture_of(self.window.id).zip(shown).is_some_and(|(window, screen)| alike(&window, &screen)) {
                                if let Some((_, at)) = &mut part.sent {
                                    *at = now;
                                }
                            } else {
                                direct = None;
                                again = now + patience;
                            }
                        }
                        continue;
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        direct = None;
                        again = now + patience;
                        continue;
                    }
                };
                let newest = part.pictures.try_iter().last().unwrap_or(first);
                // Something may have come in front since the look above: only a picture
                // between two clear looks is sent.
                if !self.look().is_some_and(|(window, seen)| seen && window.bounds == part.bounds) {
                    continue;
                }
                if part.checked.is_none_or(|at| at.elapsed() >= CHECK) {
                    let same = picture_of(self.window.id).zip(surface_fields(&newest, (bounds.width, bounds.height))).is_some_and(|(window, screen)| alike(&window, &screen));
                    if same {
                        (part.checked, part.failed) = (Some(Instant::now()), 0);
                    } else {
                        part.failed += 1;
                        // (Something moving can differ once, at first.)
                        if part.checked.is_some() || part.failed >= 3 {
                            let next = place(&bounds).map(|place| place.scale).filter(|scale| *scale != 1.0 && self.unit.is_none());
                            direct = None;
                            if let Some(scale) = next {
                                self.unit = Some(scale);
                            } else {
                                self.unit = None;
                                again = Instant::now() + patience;
                                patience = (patience * 2).min(Duration::from_secs(30));
                            }
                        }
                        continue;
                    }
                }
                last = None;
                part.sent = Some((newest.clone(), Instant::now()));
                picture(Shot::Surface(newest));
                continue;
            }
            if now >= again && steady.is_some_and(|(_, since)| since.elapsed() >= STEADY) {
                direct = self.direct(bounds, self.unit.unwrap_or(1.0));
                if direct.is_some() {
                    continue;
                }
                again = now + patience;
            }
            if now < due {
                std::thread::sleep((due - now).min(Duration::from_millis(50)));
                continue;
            }
            // (Out of sight, applications hardly draw.)
            due = now + if self.window.onscreen { Duration::from_secs(1) / self.config.fps.clamp(1, ALONE_RATE) } else { Duration::from_millis(500) };
            if let Some(pixels) = crate::window::picture(self.window.id) {
                let sum = Some(pixels.sum());
                if sum != last {
                    last = sum;
                    picture(Shot::Pixels(pixels));
                }
            }
        }
        true
    }
}

fn picture_of(id: u32) -> Option<Vec<u8>> {
    picture(id).map(|pixels| pixels.fields())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(id: u32, pid: i32, layer: i32, owner: &str, bounds: (f64, f64, f64, f64)) -> Entry {
        let (x, y, width, height) = bounds;
        Entry { id, pid, layer, visible: true, onscreen: true, shareable: true, bounds: Rect { x, y, width, height }, owner: owner.into(), title: String::new() }
    }

    #[test]
    fn only_what_hides_a_window_covers_it() {
        let game = at(1, 10, 0, "Game", (100.0, 100.0, 800.0, 600.0));
        let whole = (0.0, 0.0, 1440.0, 900.0);
        assert!(at(2, 11, 0, "Mail", (850.0, 650.0, 300.0, 300.0)).covers(&game));
        assert!(!at(2, 11, 0, "Mail", (900.0, 100.0, 300.0, 300.0)).covers(&game));
        assert!(!Entry { visible: false, ..at(2, 11, 0, "Mail", whole) }.covers(&game));
        assert!(!at(3, 12, 20, "Dock", whole).covers(&game));
        assert!(at(3, 12, 18, "Dock", whole).covers(&game));
        // Its own menus belong to it, its other windows don't.
        assert!(!at(4, 10, 101, "Game", whole).covers(&game));
        assert!(at(4, 10, 0, "Game", whole).covers(&game));
    }

    #[test]
    fn applications_windows_are_offered() {
        let window = at(1, 10, 0, "Game", (0.0, 0.0, 800.0, 600.0));
        assert!(window.pickable(1) && !window.pickable(10));
        assert!(!Entry { onscreen: false, ..window.clone() }.pickable(1));
        assert!(Entry { onscreen: false, title: "Level 1".into(), ..window.clone() }.pickable(1));
        assert!(!Entry { layer: 25, ..window.clone() }.pickable(1));
        assert!(!Entry { shareable: false, ..window.clone() }.pickable(1));
        assert!(!Entry { owner: "Dock".into(), ..window }.pickable(1));
    }

    /// The window's own picture and its part of the screen, scaled and with bars, agree;
    /// another part doesn't.
    #[test]
    fn a_screens_part_is_told_from_another() {
        let light = |x: f64, y: f64| if (x * 5.0) as u32 % 2 == (y * 3.0) as u32 % 2 { 200u8 } else { 20 };
        let (width, height, stride) = (800, 600, 800 * 4 + 64);
        let mut data = vec![0; stride * height];
        for y in 0..height {
            for x in 0..width {
                data[y * stride + x * 4..][..3].fill(light(x as f64 / 800.0, y as f64 / 600.0));
            }
        }
        let window = Pixels { width, height, stride, data };
        let screen = |zoom: f64| {
            PixelBuffer::nv12(1280, 720, |y, stride, uv, _| {
                uv.fill(128);
                for (row, line) in y.chunks_mut(stride).enumerate() {
                    for (column, pixel) in line.iter_mut().enumerate() {
                        let x = (column as f64 - 160.0) / 960.0;
                        *pixel = if (0.0..1.0).contains(&x) { 16 + (u32::from(light(x * zoom, row as f64 / 720.0 * zoom)) * 220 / 256) as u8 } else { 16 };
                    }
                }
            })
            .unwrap()
        };
        let same = |zoom| alike(&window.fields(), &surface_fields(&screen(zoom), (800.0, 600.0)).unwrap());
        assert!(same(1.0));
        assert!(!same(2.0) && !same(0.5));
        let sum = window.sum();
        let mut other = window;
        other.data[12_345] ^= 1;
        assert_ne!(other.sum(), sum);
    }

    /// Whatever windows this Mac has: listing and capturing them works or says why not.
    #[test]
    fn captures_a_window_there_is() {
        let windows = windows();
        println!("{} windows", windows.len());
        for window in windows.iter().take(3) {
            let shown = picture(window.id);
            println!("{} ({}): {:?}, a picture: {:?}", window.application, window.id, size(window.id), shown.as_ref().map(|p| (p.width, p.height)));
            let (send, shots) = mpsc::channel();
            let config = Config { window: window.id, width: 640, height: 360, fps: 60, cursor: true };
            match Capture::start(config, move |shot| drop(send.send(shot)), || {}) {
                Ok(capture) => {
                    let until = Instant::now() + Duration::from_secs(3);
                    let (mut screen, mut alone) = (0, 0);
                    while let Ok(shot) = shots.recv_timeout(until.saturating_duration_since(Instant::now())) {
                        match shot {
                            Shot::Surface(picture) => {
                                assert_eq!((picture.width(), picture.height()), (640, 360));
                                screen += 1;
                            }
                            Shot::Pixels(_) => alone += 1,
                        }
                    }
                    println!("{screen} pictures from the screen, {alone} of the window alone");
                    drop(capture);
                    assert!(shown.is_none() || screen + alone > 0, "nothing came from {}", window.application);
                }
                Err(error) => println!("not captured: {error}"),
            }
        }
        assert_eq!(size(u32::MAX), None);
    }
}
