//! Screen capture straight into the graphics card's memory (CGDisplayStream):
//! the window server scales each changed picture to the stream's size and
//! converts it to what the encoder takes. An unchanged screen costs nothing.
//!
//! Newer macOS versions can remove these functions, so all that isn't in every
//! version from 10.15 on is looked up while running.
use crate::cf::{self, constant, symbol, Owned, Ref};
use crate::pixel::NV12_VIDEO;
use crate::PixelBuffer;
use block2::{Block, RcBlock};
use dispatch2::{DispatchQueue, DispatchRetained};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Rect {
    /// What both cover, if anything.
    pub(crate) fn common(&self, other: &Self) -> Option<Self> {
        let (x, y) = (self.x.max(other.x), self.y.max(other.y));
        let width = (self.x + self.width).min(other.x + other.width) - x;
        let height = (self.y + self.height).min(other.y + other.height) - y;
        (width > 0.0 && height > 0.0).then_some(Self { x, y, width, height })
    }

    pub(crate) fn meets(&self, other: &Self) -> bool {
        self.common(other).is_some()
    }

    pub(crate) fn contains(&self, other: &Self) -> bool {
        self.common(other) == Some(*other)
    }
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGMainDisplayID() -> u32;
    fn CGGetActiveDisplayList(most: u32, displays: *mut u32, count: *mut u32) -> i32;
    fn CGDisplayBounds(display: u32) -> Rect;
    fn CGRectCreateDictionaryRepresentation(rect: Rect) -> Ref;
    fn CGDisplayCopyDisplayMode(display: u32) -> Ref;
    fn CGDisplayModeGetPixelWidth(mode: Ref) -> usize;
    fn CGDisplayModeGetPixelHeight(mode: Ref) -> usize;
    fn CGColorSpaceCreateDeviceRGB() -> Ref;
    fn CGBitmapContextCreate(data: *mut c_void, width: usize, height: usize, bits: usize, stride: usize, space: Ref, info: u32) -> Ref;
    fn CGContextDrawImage(context: Ref, to: Rect, image: Ref);
}

const UNSUPPORTED: &str = "This version of macOS doesn't let RustCord capture the screen";
const FAILED: &str = "The screen could not be captured";
/// Without the permission, or before RustCord is started again with it.
pub const DENIED: &str = "RustCord may not record the screen: allow it in System Preferences → Security & Privacy → Privacy → Screen Recording, then start RustCord again";

/// A connected screen, with its size in pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Display {
    pub id: u32,
    pub width: u32,
    pub height: u32,
}

/// The connected screens, the main one (with the menu bar) first.
pub fn displays() -> Vec<Display> {
    let mut ids = [0u32; 16];
    let mut count = 0;
    // SAFETY: at most the 16 ids there is room for are written.
    let listed = unsafe { CGGetActiveDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut count) };
    if listed != 0 {
        return Vec::new();
    }
    // SAFETY: a plain query.
    let main = unsafe { CGMainDisplayID() };
    let mut displays: Vec<Display> = ids[..(count as usize).min(ids.len())].iter().filter_map(|&id| display(id)).collect();
    displays.sort_by_key(|display| display.id != main);
    displays
}

/// The connected screen `id`.
pub fn display(id: u32) -> Option<Display> {
    // SAFETY: the mode (null for an unknown screen) is owned and released here.
    let (width, height) = unsafe {
        let mode = Owned(CGDisplayCopyDisplayMode(id));
        if mode.0.is_null() {
            return None;
        }
        (CGDisplayModeGetPixelWidth(mode.0), CGDisplayModeGetPixelHeight(mode.0))
    };
    let (width, height) = (u32::try_from(width).ok()?, u32::try_from(height).ok()?);
    (width > 1 && height > 1).then_some(Display { id, width, height })
}

/// Where a screen is among the others, in points.
pub(crate) fn bounds(id: u32) -> Rect {
    // SAFETY: a plain query.
    unsafe { CGDisplayBounds(id) }
}

/// Whether RustCord may record the screen; if not, macOS asks (once).
pub(crate) fn allowed() -> bool {
    let ask = |name| {
        // SAFETY: both functions take nothing and return a C `bool`.
        symbol(name).map(|function| unsafe { std::mem::transmute::<*mut c_void, extern "C" fn() -> bool>(function)() })
    };
    // (Where these are missing, creating the capture asks, and fails.)
    ask(c"CGPreflightScreenCaptureAccess").unwrap_or(true) || ask(c"CGRequestScreenCaptureAccess").unwrap_or(true)
}

/// A picture of a screen as it is now, `width` × `height` RGBA.
pub fn still(id: u32, width: usize, height: usize) -> Option<Vec<u8>> {
    /// RGB and a byte left alone, in that order.
    const NONE_SKIP_LAST: u32 = 5;
    let create = symbol(c"CGDisplayCreateImage")?;
    let mut pixels = vec![255u8; width.checked_mul(height)?.checked_mul(4)?];
    // SAFETY: the function takes a screen and returns an image to release, or null; the
    // context draws into `pixels`, of the size it is told, and goes before it.
    unsafe {
        let create = std::mem::transmute::<*mut c_void, extern "C" fn(u32) -> Ref>(create);
        let image = Owned(create(id));
        if image.0.is_null() {
            return None;
        }
        let space = Owned(CGColorSpaceCreateDeviceRGB());
        let context = Owned(CGBitmapContextCreate(pixels.as_mut_ptr().cast(), width, height, 8, width * 4, space.0, NONE_SKIP_LAST));
        if context.0.is_null() {
            return None;
        }
        CGContextDrawImage(context.0, Rect { x: 0.0, y: 0.0, width: width as f64, height: height as f64 }, image.0);
    }
    for pixel in pixels.chunks_exact_mut(4) {
        pixel[3] = 255;
    }
    Some(pixels)
}

#[derive(Clone, Copy, Debug)]
pub struct Config {
    pub display: u32,
    /// Only this part of it.
    pub part: Option<Rect>,
    /// The pictures' size: the screen is scaled into it.
    pub width: u32,
    pub height: u32,
    /// Pictures a second: at least as many come as the screen changes, up to nearly twice.
    pub fps: u32,
    pub cursor: bool,
}

/// What the capture calls: a status, the time, the picture's `IOSurface`, and what changed.
type Handler = dyn Fn(i32, u64, *const c_void, *const c_void);
type Create = unsafe extern "C" fn(u32, usize, usize, i32, Ref, *const DispatchQueue, *const Block<Handler>) -> Ref;
type Control = unsafe extern "C" fn(Ref) -> i32;

/// A screen being captured, until dropped.
pub struct Capture {
    stream: Owned,
    stop: Control,
    ended: mpsc::Receiver<()>,
    _handler: RcBlock<Handler>,
    _queue: DispatchRetained<DispatchQueue>,
}

impl Drop for Capture {
    fn drop(&mut self) {
        // SAFETY: a stream that was started.
        unsafe { (self.stop)(self.stream.0) };
        // It may only be released once it says it has stopped.
        if self.ended.recv_timeout(Duration::from_millis(500)).is_err() {
            // (It never did: leaving it is safer than freeing what it still uses.)
            std::mem::forget(std::mem::replace(&mut self.stream, Owned(std::ptr::null())));
        }
    }
}

impl Capture {
    /// Every changed picture goes to `picture`, on a thread of the capture's own; `closed`
    /// is called if macOS ends it (the screen was unplugged).
    pub fn start(config: Config, picture: impl Fn(PixelBuffer) + 'static, closed: impl Fn() + 'static) -> Result<Self, &'static str> {
        const COMPLETE: i32 = 0;
        const STOPPED: i32 = 3;
        let functions = (|| Some((symbol(c"CGDisplayStreamCreateWithDispatchQueue")?, symbol(c"CGDisplayStreamStart")?, symbol(c"CGDisplayStreamStop")?)))();
        let Some((create, start, stop)) = functions else { return Err(UNSUPPORTED) };
        // SAFETY: the functions' types, as CGDisplayStream.h declares them.
        let (create, start, stop) = unsafe {
            (std::mem::transmute::<*mut c_void, Create>(create), std::mem::transmute::<*mut c_void, Control>(start), std::mem::transmute::<*mut c_void, Control>(stop))
        };
        if !allowed() {
            return Err(DENIED);
        }
        // The screen's own beat decides when pictures come: asked for exactly every 1/60 s,
        // a 75 Hz screen gives 37 a second and a 144 Hz one 48, since each has to wait for
        // the next beat. So up to nearly twice as many may come, never fewer; whoever
        // takes them leaves out what is too many.
        let rate = cf::float(0.55 / f64::from(config.fps.max(1)));
        // The most there may be: those shown, encoded and waiting are all in use at once,
        // and without a free one the capture skips a picture.
        let depth = cf::int(8);
        // SAFETY: a new dictionary, owned here.
        let part = config.part.map(|part| Owned(unsafe { CGRectCreateDictionaryRepresentation(part) }));
        let options = [
            (constant(c"kCGDisplayStreamSourceRect"), part.as_ref().map(|part| part.0)),
            (constant(c"kCGDisplayStreamMinimumFrameTime"), Some(rate.0)),
            (constant(c"kCGDisplayStreamQueueDepth"), Some(depth.0)),
            (constant(c"kCGDisplayStreamShowCursor"), Some(cf::boolean(config.cursor))),
            (constant(c"kCGDisplayStreamPreserveAspectRatio"), Some(cf::boolean(true))),
            (constant(c"kCGDisplayStreamYCbCrMatrix"), constant(c"kCGDisplayStreamYCbCrMatrix_ITU_R_601_4")),
        ];
        if config.part.is_some() && options[0].0.is_none() {
            return Err(UNSUPPORTED);
        }
        let options = cf::dictionary(&options.into_iter().filter_map(|(key, value)| key.zip(value)).collect::<Vec<_>>());
        let (over, ended) = mpsc::sync_channel(1);
        let stopping = Arc::new(AtomicBool::new(false));
        let handler: RcBlock<Handler> = RcBlock::new(move |status: i32, _time: u64, surface: *const c_void, _changed: *const c_void| {
            if status == COMPLETE && !surface.is_null() {
                // SAFETY: the capture's surface, alive during this call.
                if let Some(buffer) = unsafe { PixelBuffer::lent(surface) } {
                    picture(buffer);
                }
            } else if status == STOPPED && !stopping.swap(true, Ordering::AcqRel) {
                let _ = over.try_send(());
                closed();
            }
        });
        let queue = DispatchQueue::new("rustcord-screen-capture", None);
        // SAFETY: the options, queue and handler are kept by the stream (and by `Self`).
        let stream = Owned(unsafe { create(config.display, config.width as usize, config.height as usize, NV12_VIDEO as i32, options.0, &raw const *queue, &raw const *handler) });
        if stream.0.is_null() {
            // (Catalina's answer when RustCord isn't allowed to.)
            return Err(if display(config.display).is_some() { DENIED } else { FAILED });
        }
        // SAFETY: the stream just made.
        if unsafe { start(stream.0) } != 0 {
            return Err(FAILED);
        }
        Ok(Self { stream, stop, ended, _handler: handler, _queue: queue })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A build machine may have no screen, or not let the tests record it: what
    /// is there has to work, and nothing may hang or crash.
    #[test]
    fn captures_the_screens_there_are() {
        for Display { id, width, height } in displays() {
            assert_eq!(display(id), Some(Display { id, width, height }));
            println!("screen {id}: {width}x{height}, a still: {}", still(id, 320, 180).is_some());
            let (send, pictures) = mpsc::channel();
            match Capture::start(Config { display: id, part: None, width: 1280, height: 720, fps: 60, cursor: true }, move |p| drop(send.send(p)), || {}) {
                Ok(capture) => {
                    if let Ok(picture) = pictures.recv_timeout(Duration::from_secs(5)) {
                        assert_eq!((picture.width(), picture.height()), (1280, 720));
                        assert!(picture.read(|planes| planes.first.len()).unwrap() >= 1280 * 720);
                        println!("captured {:?}, {:?}", picture.layout(), picture.matrix());
                    } else {
                        println!("no picture came");
                    }
                    drop(capture);
                }
                Err(e) => println!("not captured: {e}"),
            }
        }
    }
}
