// RustCord's own (MIT OR Apache-2.0, like the rest of this crate). See crates/voice/NOTICE.md.
//! Screens and cameras on macOS, from 10.15 on. The screen capture (or the camera) puts each
//! picture into memory the video hardware shares, already in the stream's size and colours,
//! and the encoder and the preview take it from there: the processor never touches a pixel,
//! so neither RustCord's memory nor its processor time grows with the picture. (Except for a
//! window something else covers: see `macvideo::window`.)
use super::{
    AudioChunk, BACKGROUND_PREVIEW, Change, EncodedFrame, EncoderWatch, FRONT_PREVIEW, Failures, IN_FRONT, KEYFRAME_SECONDS, MAX_ENCODED_BYTES,
    NativeSource, PREVIEW_WIDTH, PreviewPacer, RawFrame, Settings, Shared, Silence, SourceId, affordable_size, audio_macos, camera, convert, encode_due,
    encode_yuv, on_beat, preview_size, software_rate_change,
};
use crate::{
    stats::{Counters, Engine},
    video_receive::Publisher,
};
use macvideo::{PixelBuffer, encode, screen, window};
use std::{
    any::Any,
    cell::RefCell,
    sync::{
        Arc, Condvar, Mutex, PoisonError,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::Receiver,
    },
    time::{Duration, Instant},
};
use tokio::sync::mpsc::Sender;

const UNPLUGGED: &str = "That screen is no longer connected";
const CLOSED: &str = "That window is no longer open";
const STOPPED: &str = "The selected screen or window stopped sharing";
/// Newer macOS versions call their settings differently.
const DENIED: &str = "RustCord may not record the screen: allow it in System Settings → Privacy & Security → Screen Recording, then start RustCord again";
/// Pictures being encoded at once. An Intel Mac's video hardware hands each back two or
/// three pictures later; with fewer under way it would have to leave some out.
const AT_ONCE: usize = 4;
/// A screen that stands still is sent this many times more, this far apart: the first
/// picture after a change has to be coarse to be quick, these make its text sharp.
/// (The encoder holds the last two or three until others come: these push them out too.)
const SHARPEN: u32 = 6;
const SHARPEN_INTERVAL: Duration = Duration::from_millis(50);
/// After that this often, at next to no cost: whoever missed the last packets of a picture
/// only finds out, and asks for them, when another comes.
const KEEP_ALIVE: Duration = Duration::from_millis(500);
/// How long a screen that went away (it slept, or its resolution changed) may take to return.
const GONE: Duration = Duration::from_secs(8);

fn display(id: u64) -> Result<screen::Display, &'static str> {
    u32::try_from(id).ok().and_then(screen::display).ok_or(UNPLUGGED)
}

fn window_id(id: u64) -> Result<u32, &'static str> {
    u32::try_from(id).map_err(|_| CLOSED)
}

pub(super) fn sources() -> Vec<NativeSource> {
    let displays = screen::displays().into_iter().enumerate().map(|(index, display)| NativeSource {
        id: SourceId::Display(u64::from(display.id)),
        name: format!("Screen {} ({} × {})", index + 1, display.width, display.height),
    });
    let windows = window::windows().into_iter().map(|window| NativeSource {
        id: SourceId::Window(u64::from(window.id)),
        name: window_name(window.application, &window.title),
    });
    displays.chain(windows).collect()
}

/// macOS gives the titles only to applications that may record the screen.
fn window_name(application: String, title: &str) -> String {
    let title = title.trim();
    if title.is_empty() || title == application { application } else { format!("{title} - {application}") }
}

pub(super) fn source_size(id: SourceId) -> Result<(u32, u32), &'static str> {
    match id {
        SourceId::Window(id) => window::size(window_id(id)?).ok_or(CLOSED),
        SourceId::Display(id) => display(id).map(|display| (display.width, display.height)),
        _ => Err(UNPLUGGED),
    }
}

pub(super) fn thumbnail(id: SourceId, max_width: usize) -> Option<(usize, usize, Vec<u8>)> {
    let id = match id {
        SourceId::Window(id) => return window_still(window_id(id).ok()?, max_width),
        SourceId::Display(id) => id,
        _ => return None,
    };
    let display = display(id).ok()?;
    let (width, height) = preview_size(display.width as usize, display.height as usize, max_width);
    screen::still(display.id, width, height).map(|rgba| (width, height, rgba))
}

fn window_still(id: u32, max_width: usize) -> Option<(usize, usize, Vec<u8>)> {
    let picture = window::picture(id)?;
    let (width, height) = preview_size(picture.width, picture.height, max_width);
    Some((width, height, shrink(&picture, width, height)))
}

/// Blue, green and red to a smaller RGBA picture: each pixel is the mean of a few spread
/// over the place it stands for.
fn shrink(picture: &window::Pixels, width: usize, height: usize) -> Vec<u8> {
    const EACH_WAY: usize = 4;
    let mut out = Vec::with_capacity(width * height * 4);
    for y in 0..height {
        for x in 0..width {
            let mut sum = [0u32; 3];
            for sample in 0..EACH_WAY * EACH_WAY {
                let row = ((y * EACH_WAY + sample / EACH_WAY) * picture.height + picture.height / 2) / (height * EACH_WAY);
                let column = ((x * EACH_WAY + sample % EACH_WAY) * picture.width + picture.width / 2) / (width * EACH_WAY);
                let at = row.min(picture.height - 1) * picture.stride + column.min(picture.width - 1) * 4;
                for (sum, value) in sum.iter_mut().zip([picture.data[at + 2], picture.data[at + 1], picture.data[at]]) {
                    *sum += u32::from(value);
                }
            }
            let [r, g, b] = sum.map(|sum| (sum / (EACH_WAY * EACH_WAY) as u32) as u8);
            out.extend_from_slice(&[r, g, b, 255]);
        }
    }
    out
}

/// A window's picture in the stream's size and colours, with bars where the shapes differ.
/// `planes` is reused from one picture to the next.
fn fitted(picture: window::Pixels, width: usize, height: usize, planes: &mut Vec<u8>) -> Result<PixelBuffer, &'static str> {
    let (Ok(from_width), Ok(from_height)) = (u32::try_from(picture.width), u32::try_from(picture.height)) else {
        return Err("Screen capture returned an unsupported frame size");
    };
    let frame = RawFrame { width: from_width, height: from_height, stride: picture.stride, data: picture.data };
    planes.resize(width * height * 3 / 2, 0);
    convert::bgra_to_yuv420(&frame, width, height, convert::Chroma::Interleaved, planes)?;
    let (from_luma, from_chroma) = planes.split_at(width * height);
    PixelBuffer::nv12(width, height, |luma, luma_stride, chroma, chroma_stride| {
        for (to, from) in [(luma.chunks_mut(luma_stride), from_luma), (chroma.chunks_mut(chroma_stride), from_chroma)] {
            for (to, from) in to.zip(from.chunks_exact(width)) {
                to[..width].copy_from_slice(from);
            }
        }
    })
}

/// The newest picture captured, until the encoder takes it: a slow encoder skips pictures
/// instead of falling behind.
#[derive(Default)]
struct Newest {
    picture: Mutex<Option<PixelBuffer>>,
    came: Condvar,
}

impl Newest {
    fn put(&self, picture: PixelBuffer) {
        let old = self.picture.lock().unwrap_or_else(PoisonError::into_inner).replace(picture);
        self.came.notify_one();
        drop(old);
    }

    fn take(&self, patience: Duration) -> Option<PixelBuffer> {
        let slot = self.picture.lock().unwrap_or_else(PoisonError::into_inner);
        let (mut slot, _) = self
            .came
            .wait_timeout_while(slot, patience, |picture| picture.is_none())
            .unwrap_or_else(PoisonError::into_inner);
        slot.take()
    }
}

/// One running capture. Dropping it ends it.
struct Capturing {
    newest: Arc<Newest>,
    /// Set when it ends by itself.
    ended: Arc<AtomicBool>,
    _source: Box<dyn Any>,
}

impl Capturing {
    fn start(settings: Settings, cancel: &Arc<AtomicBool>) -> Result<Self, &'static str> {
        let newest = Arc::new(Newest::default());
        let ended = Arc::new(AtomicBool::new(false));
        let put = {
            let newest = newest.clone();
            move |picture| newest.put(picture)
        };
        let source: Box<dyn Any> = match settings.source {
            SourceId::Camera(id) => Box::new(camera::Camera::start(
                id,
                (settings.width, settings.height),
                camera::Outputs { deliver: Box::new(put), stop: ended.clone(), cancel: cancel.clone() },
            )?),
            SourceId::Window(id) => {
                let (width, height) = (settings.width as usize, settings.height as usize);
                let config = window::Config { window: window_id(id)?, width: settings.width, height: settings.height, fps: settings.fps, cursor: settings.cursor };
                let planes = RefCell::new(Vec::new());
                let put = move |shot| match shot {
                    window::Shot::Surface(picture) => put(picture),
                    window::Shot::Pixels(picture) => match fitted(picture, width, height, &mut planes.borrow_mut()) {
                        Ok(picture) => put(picture),
                        Err(error) => log::debug!("stream: {error}"),
                    },
                };
                let closed = {
                    let ended = ended.clone();
                    move || ended.store(true, Ordering::Release)
                };
                Box::new(window::Capture::start(config, put, closed).map_err(denied)?)
            }
            SourceId::Display(id) => {
                let config = screen::Config {
                    display: display(id)?.id,
                    part: None,
                    width: settings.width,
                    height: settings.height,
                    fps: settings.fps,
                    cursor: settings.cursor,
                };
                let closed = {
                    let ended = ended.clone();
                    move || ended.store(true, Ordering::Release)
                };
                Box::new(screen::Capture::start(config, put, closed).map_err(denied)?)
            }
            _ => return Err(UNPLUGGED),
        };
        Ok(Self { newest, ended, _source: source })
    }
}

fn denied(error: &'static str) -> &'static str {
    if error == screen::DENIED && camera::at_least_macos(13) { DENIED } else { error }
}

/// Where encoded pictures go: straight from VideoToolbox's thread to the transport.
struct Outlet {
    send: Sender<EncodedFrame>,
    ready: Arc<AtomicBool>,
    keyframe: Arc<AtomicBool>,
    stats: Arc<Counters>,
    origin: Instant,
    /// A picture was lost after encoding: nothing until the next key frame can be shown.
    broken: AtomicBool,
    /// Whether to try the video hardware at all.
    hardware: AtomicBool,
}

impl Outlet {
    fn lose(&self) {
        self.stats.dropped(1);
        self.broken.store(true, Ordering::Release);
        self.keyframe.store(true, Ordering::Release);
    }

    fn pass(&self, data: Vec<u8>, keyframe: bool, forced: bool, at: Duration) {
        if forced && !keyframe {
            self.keyframe.store(true, Ordering::Release);
        }
        if data.is_empty() {
            // (Left out before encoding: later pictures don't need it.)
            self.stats.dropped(1);
            return;
        }
        if data.len() > MAX_ENCODED_BYTES {
            return self.lose();
        }
        if keyframe {
            self.broken.store(false, Ordering::Release);
        } else if self.broken.load(Ordering::Acquire) {
            self.stats.dropped(1);
            return;
        }
        if !self.ready.load(Ordering::Acquire) {
            return;
        }
        let frame = EncodedFrame {
            data,
            timestamp: (at.as_micros() * 90 / 1000) as u32,
            captured: self.origin + at,
            keyframe,
        };
        if self.send.try_send(frame).is_err() {
            self.lose();
        }
    }
}

/// VideoToolbox, or OpenH264 where that is turned off or fails.
enum Encoder {
    VideoToolbox { encoder: encode::Encoder, state: Arc<State>, watch: EncoderWatch },
    OpenH264 {
        encoder: Box<openh264::encoder::Encoder>,
        bitrate: u32,
        /// Reused colour planes.
        chroma: Vec<u8>,
    },
}

/// What VideoToolbox's thread says about one encoder.
#[derive(Default)]
struct State {
    /// Pictures it gave back, or said it left out.
    answers: AtomicUsize,
    failed: AtomicBool,
    /// It was given up on: what may still come from it is no use.
    dead: AtomicBool,
}

impl Encoder {
    fn new(settings: Settings, bitrate: u32, outlet: &Arc<Outlet>) -> Result<Self, &'static str> {
        if crate::settings::video_hardware_acceleration() && outlet.hardware.load(Ordering::Acquire) {
            let config = encode::Config {
                width: settings.width,
                height: settings.height,
                fps: settings.fps,
                bit_rate: bitrate,
                keyframe_seconds: KEYFRAME_SECONDS,
            };
            let state = Arc::new(State::default());
            let (to, says) = (outlet.clone(), state.clone());
            match encode::Encoder::new(config, move |encoded| {
                says.answers.fetch_add(1, Ordering::AcqRel);
                match encoded {
                    _ if says.dead.load(Ordering::Acquire) => {}
                    Ok(encoded) => to.pass(encoded.data, encoded.keyframe, encoded.forced, encoded.at),
                    Err(_) => says.failed.store(true, Ordering::Release),
                }
            }) {
                Ok(encoder) => return Ok(Self::VideoToolbox { encoder, state, watch: EncoderWatch::new(Instant::now()) }),
                Err(error) => log::warn!("stream: {error}, using OpenH264"),
            }
        }
        Self::software(settings, bitrate)
    }

    fn software(settings: Settings, bitrate: u32) -> Result<Self, &'static str> {
        Ok(Self::OpenH264 { encoder: Box::new(super::encoder(settings, bitrate)?), bitrate, chroma: Vec::new() })
    }

    fn engine(&self) -> Engine {
        match self {
            Self::VideoToolbox { encoder, .. } if encoder.hardware() => Engine::VideoToolboxHardware,
            Self::VideoToolbox { .. } => Engine::VideoToolbox,
            Self::OpenH264 { .. } => Engine::OpenH264,
        }
    }

    fn busy(&self) -> usize {
        match self {
            Self::VideoToolbox { encoder, .. } => encoder.busy(),
            Self::OpenH264 { .. } => 0,
        }
    }

    /// Whether it failed, or takes pictures without giving any back.
    fn broken(&mut self, now: Instant) -> bool {
        match self {
            Self::VideoToolbox { encoder, state, watch } => {
                state.failed.load(Ordering::Acquire) || watch.stuck(state.answers.load(Ordering::Acquire), encoder.busy() >= AT_ONCE, now)
            }
            Self::OpenH264 { .. } => false,
        }
    }

    /// Get rid of a broken one without waiting for it: that may take forever.
    fn abandon(self) {
        if let Self::VideoToolbox { encoder, state, .. } = self {
            state.dead.store(true, Ordering::Release);
            let _ = std::thread::Builder::new().name("rustcord-encoder-end".into()).spawn(move || drop(encoder));
        }
    }

    fn set_bitrate(&mut self, settings: Settings, target: u32) -> Result<(), &'static str> {
        match self {
            Self::VideoToolbox { encoder, .. } => encoder.set_bit_rate(target),
            // (A new encoder starts with a key frame: only for large moves.)
            Self::OpenH264 { bitrate, .. } if software_rate_change(*bitrate, target) => {
                *self = Self::software(settings, target)?;
                Ok(())
            }
            Self::OpenH264 { .. } => Ok(()),
        }
    }

    fn encode(&mut self, settings: Settings, picture: &PixelBuffer, at: Duration, keyframe: bool, outlet: &Outlet) -> Result<(), &'static str> {
        match self {
            Self::VideoToolbox { encoder, watch, .. } => {
                watch.gave();
                encoder.encode(picture, at, keyframe)
            }
            Self::OpenH264 { encoder, chroma, .. } => {
                let (width, height) = (settings.width as usize, settings.height as usize);
                let (data, is_keyframe) = picture.read(|planes| {
                    if (planes.width, planes.height) != (width, height) || planes.second.is_empty() {
                        return Err("Screen capture returned an unsupported frame size");
                    }
                    let size = width / 2 * (height / 2);
                    chroma.resize(size * 2, 0);
                    let (u, v) = chroma.split_at_mut(size);
                    let rows = planes.second.chunks(planes.second_stride);
                    for ((row, u), v) in rows.zip(u.chunks_exact_mut(width / 2)).zip(v.chunks_exact_mut(width / 2)) {
                        for ((pair, u), v) in row.chunks_exact(2).zip(u).zip(v) {
                            (*u, *v) = (pair[0], pair[1]);
                        }
                    }
                    encode_yuv(
                        encoder,
                        &openh264::formats::YUVSlices::new(
                            (planes.first, u, v),
                            (width, height),
                            (planes.first_stride, width / 2, width / 2),
                        ),
                        keyframe,
                    )
                })??;
                outlet.pass(data, is_keyframe, keyframe, at);
                Ok(())
            }
        }
    }
}

pub(super) fn run(
    shared: &Shared,
    send: &Sender<EncodedFrame>,
    audio: Option<Sender<AudioChunk>>,
    changes: &Receiver<Change>,
) -> Result<(), &'static str> {
    const PATIENCE: Duration = Duration::from_secs(15);
    let Shared { stop, ready, keyframe, bitrate, audio_epoch, preview, preview_wanted, .. } = shared;
    let mut settings = shared.settings;
    let over = || stop.load(Ordering::Acquire) || send.is_closed();
    if over() {
        return Ok(());
    }
    // RTP timestamps count from the start of this share, across changes of what it shows.
    let origin = Instant::now();
    let outlet = Arc::new(Outlet {
        send: send.clone(),
        ready: ready.clone(),
        keyframe: keyframe.clone(),
        stats: preview.stats.clone(),
        origin,
        broken: AtomicBool::new(false),
        hardware: AtomicBool::new(true),
    });
    let mut capture = Capturing::start(settings, stop)?;
    // A window's sound is that of its application.
    let heard = |settings: Settings| {
        let id = if let SourceId::Window(id) = settings.source { window_id(id).ok() } else { None };
        macvideo::sound::show(id.and_then(window::owner));
    };
    heard(settings);
    let listen = |settings: Settings| {
        let send = audio.as_ref().filter(|_| settings.audio)?;
        audio_macos::Worker::start(send.clone(), ready.clone(), audio_epoch.clone())
    };
    let mut sound = listen(settings);
    let mut encoding: Option<Encoder> = None;
    let mut latest: Option<PixelBuffer> = None;
    let mut waiting_since = Some(Instant::now());
    let mut next_frame = Instant::now();
    let mut publisher = Publisher::new(preview.clone());
    let mut preview_pacer = PreviewPacer::default();
    // The size encoded at, as far as the bitrate goes.
    let mut size = (settings.width, settings.height);
    // How often the picture on a still screen has been sent again.
    let mut sharpened = SHARPEN;
    let mut last_sent = Instant::now();
    let mut failures = Failures::default();
    let mut silence = Silence::new(Instant::now());
    let shown = |settings: Settings| match settings.source {
        SourceId::Display(_) => source_size(settings.source).ok(),
        _ => None,
    };
    let mut screen_size = shown(settings);
    let mut looked = Instant::now();
    // Since when the screen is away, and when its capture is next started again.
    let mut gone: Option<Instant> = None;
    let mut again = Instant::now();

    while !over() {
        if let Ok((next, _, reply)) = changes.try_recv() {
            drop(capture);
            let started = Capturing::start(next, stop);
            let _ = reply.send(started.as_ref().map(|_| ()).map_err(|error| *error));
            capture = match started {
                Ok(started) => {
                    settings = next;
                    started
                }
                // What was shared before carries on; if even that fails, the share ends.
                Err(_) => Capturing::start(settings, stop)?,
            };
            heard(settings);
            // (The sound goes on as it was, unless it is what was switched.)
            if settings.audio != sound.is_some() {
                // (The old one ends first: there is one tap on the Mac's sound.)
                drop(sound.take());
                sound = listen(settings);
            }
            // A new size or rate needs a new encoder, which starts with a key frame.
            audio_epoch.fetch_add(1, Ordering::AcqRel);
            preview.stats.set_size(settings.width as usize, settings.height as usize);
            size = (settings.width, settings.height);
            encoding = None;
            latest = None;
            keyframe.store(true, Ordering::Release);
            preview_pacer = PreviewPacer::default();
            waiting_since = Some(Instant::now());
            next_frame = Instant::now();
            silence = Silence::new(Instant::now());
            screen_size = shown(settings);
            gone = None;
        } else if capture.ended.load(Ordering::Acquire) {
            match settings.source {
                SourceId::Camera(_) => return Err("The camera stopped; it may have been unplugged"),
                SourceId::Display(_) => {}
                _ => return Err(STOPPED),
            }
            // The screen may only sleep or change its resolution. Meanwhile viewers keep the
            // last picture.
            let now = Instant::now();
            if gone.get_or_insert(now).elapsed() > GONE {
                return Err(STOPPED);
            }
            if now >= again {
                again = now + Duration::from_millis(500);
                if let Ok(started) = Capturing::start(settings, stop) {
                    log::info!("stream: the screen's capture had ended, started again");
                    capture = started;
                    screen_size = shown(settings);
                }
            }
        } else if matches!(settings.source, SourceId::Display(_)) && looked.elapsed() >= Duration::from_secs(1) {
            looked = Instant::now();
            let size = shown(settings);
            let resized = size.is_some() && size != screen_size;
            if silence.too_long(looked) || resized {
                // (The old one goes only once the new one runs.)
                if let Ok(started) = Capturing::start(settings, stop) {
                    capture = started;
                    screen_size = size;
                }
            }
        }
        let picture = capture.newest.take(SHARPEN_INTERVAL);
        if over() {
            break;
        }
        let now = Instant::now();
        let fresh = picture.is_some();
        if let Some(picture) = picture {
            waiting_since = None;
            gone = None;
            silence.picture(now);
            latest = Some(picture);
        }
        let Some(picture) = &latest else {
            if waiting_since.is_some_and(|since| since.elapsed() > PATIENCE) {
                return Err("No screen frames received; check the selected source and screen recording permission");
            }
            continue;
        };
        let shown_every = Duration::from_secs_f64(0.9 / f64::from(settings.fps));
        let shown_every = shown_every.max(if IN_FRONT.load(Ordering::Relaxed) { FRONT_PREVIEW } else { BACKGROUND_PREVIEW });
        if preview_pacer.due(fresh, now, shown_every, preview_wanted) {
            let (width, height) = preview_size(settings.width as usize, settings.height as usize, PREVIEW_WIDTH);
            publisher.publish_surface(width, height, picture.clone())?;
        }
        // Local capture remains available while alone; only secure media is encoded or queued.
        if !ready.load(Ordering::Acquire) {
            encoding = None;
            keyframe.store(true, Ordering::Release);
            continue;
        }
        if encoding.as_mut().is_some_and(|encoder| encoder.broken(now)) {
            let give_up = failures.again(now);
            log::warn!("stream: VideoToolbox stopped, {}", if give_up { "using OpenH264" } else { "starting it again" });
            outlet.hardware.store(!give_up, Ordering::Release);
            if let Some(encoder) = encoding.take() {
                encoder.abandon();
            }
            keyframe.store(true, Ordering::Release);
        }
        if fresh || keyframe.load(Ordering::Acquire) {
            sharpened = 0;
        } else if sharpened >= SHARPEN && last_sent.elapsed() < KEEP_ALIVE {
            continue;
        }
        let due = if fresh && !matches!(settings.source, SourceId::Camera(_)) {
            on_beat(settings.fps, now, &mut next_frame)
        } else {
            encode_due(settings, fresh, now, &mut next_frame)
        };
        if !due {
            continue;
        }
        // Drop before encoding while the transport or the encoder is behind, so no picture
        // sent later depends on one the viewers never got.
        let busy = encoding.as_ref().map_or(0, Encoder::busy);
        if busy >= AT_ONCE || send.capacity() <= busy {
            preview.stats.dropped(1);
            continue;
        }
        let target = bitrate.load(Ordering::Acquire).clamp(250_000, settings.bit_rate());
        // VideoToolbox scales what it is given to the size it encodes at.
        let affordable = affordable_size(settings, target, size.1);
        if affordable != size && !matches!(encoding, Some(Encoder::OpenH264 { .. })) {
            log::info!("stream: {} x {} from here on, for {} kbit/s", affordable.0, affordable.1, target / 1000);
            size = affordable;
            encoding = None;
        }
        let encoder = match &mut encoding {
            Some(encoder) => {
                if let Err(error) = encoder.set_bitrate(settings, target) {
                    log::debug!("stream: {error}");
                }
                encoder
            }
            none => {
                let encoder = none.insert(Encoder::new(Settings { width: size.0, height: size.1, ..settings }, target, &outlet)?);
                if matches!(encoder, Encoder::OpenH264 { .. }) {
                    // (It takes only pictures of its own size.)
                    size = (settings.width, settings.height);
                    *encoder = Encoder::software(settings, target)?;
                }
                preview.stats.set_size(size.0 as usize, size.1 as usize);
                keyframe.store(true, Ordering::Release);
                encoder
            }
        };
        preview.stats.set_engine(encoder.engine());
        let force = keyframe.swap(false, Ordering::AcqRel);
        if let Err(error) = encoder.encode(settings, picture, now.duration_since(origin), force, &outlet) {
            keyframe.store(true, Ordering::Release);
            match encoder {
                Encoder::OpenH264 { .. } => return Err(error),
                Encoder::VideoToolbox { state, .. } => state.failed.store(true, Ordering::Release),
            }
        }
        last_sent = now;
        if !fresh {
            sharpened = (sharpened + 1).min(SHARPEN);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grey(settings: Settings, light: u8) -> PixelBuffer {
        PixelBuffer::nv12(settings.width as usize, settings.height as usize, |y, _, uv, _| {
            y.fill(light);
            uv.fill(128);
        })
        .unwrap()
    }

    #[test]
    fn both_encoders_send_key_frames_first_and_recover_from_a_full_queue() {
        let settings = Settings::new(SourceId::Display(1), (640, 360), crate::StreamQuality { max_height: 360, fps: 60 }, false).unwrap();
        for hardware in [true, false] {
            let (send, mut frames) = tokio::sync::mpsc::channel(2);
            let outlet = Arc::new(Outlet {
                send,
                ready: Arc::new(AtomicBool::new(true)),
                keyframe: Arc::new(AtomicBool::new(false)),
                stats: Arc::default(),
                origin: Instant::now(),
                broken: AtomicBool::new(false),
                hardware: AtomicBool::new(hardware),
            });
            let mut encoder = Encoder::new(settings, 1_000_000, &outlet).unwrap();
            assert_eq!(matches!(encoder, Encoder::VideoToolbox { .. }), hardware);
            // Small steps: OpenH264 takes a jump in brightness for a new scene, and sends a key frame.
            let mut encode = |step: u64, keyframe: bool| {
                encoder.encode(settings, &grey(settings, 60 + step as u8 * 2), Duration::from_millis(step * 100), keyframe, &outlet).unwrap();
                if let Encoder::VideoToolbox { encoder, .. } = &mut encoder {
                    encoder.flush();
                }
            };
            encode(0, true);
            encode(1, false);
            let first = frames.try_recv().unwrap();
            assert!(first.keyframe && crate::video_codec::has_parameter_sets(&first.data));
            assert_eq!(first.timestamp, 0);
            let second = frames.try_recv().unwrap();
            assert!(!second.keyframe);
            assert_eq!(second.timestamp, 9000);
            // The queue is full at the third: what follows it is no use without a key frame.
            for step in 2..5 {
                encode(step, false);
            }
            assert!(outlet.keyframe.swap(false, Ordering::AcqRel));
            while frames.try_recv().is_ok() {}
            encode(5, false);
            assert!(frames.try_recv().is_err());
            encode(6, true);
            assert!(frames.try_recv().unwrap().keyframe);
            assert!(!encoder.broken(Instant::now()));
        }
    }

    #[test]
    fn the_newest_picture_wins() {
        let settings = Settings::new(SourceId::Display(1), (64, 48), crate::StreamQuality::default(), false).unwrap();
        let newest = Newest::default();
        assert!(newest.take(Duration::from_millis(1)).is_none());
        let (old, new) = (grey(settings, 1), grey(settings, 2));
        newest.put(old);
        newest.put(new.clone());
        assert!(newest.take(Duration::ZERO) == Some(new));
        assert!(newest.take(Duration::ZERO).is_none());
    }

    #[test]
    fn screens_are_listed_with_their_sizes() {
        for source in sources().iter().filter(|source| matches!(source.id, SourceId::Display(_))) {
            let (width, height) = source_size(source.id).unwrap();
            assert!(source.name.contains(&format!("{width} × {height}")));
        }
        assert_eq!(source_size(SourceId::Window(u64::from(u32::MAX))), Err(CLOSED));
        assert_eq!(source_size(SourceId::Window(u64::MAX)), Err(CLOSED));
        assert_eq!(window_name("Safari".into(), " Rust "), "Rust - Safari");
        assert_eq!(window_name("Notes".into(), "Notes"), "Notes");
        assert_eq!(window_name("Game".into(), ""), "Game");
    }

    /// A window's picture (red, wider than the stream) keeps its shape and colour.
    #[test]
    fn a_window_fits_into_the_stream() {
        let (width, height, stride) = (400, 100, 400 * 4 + 32);
        let picture = || window::Pixels { width, height, stride, data: [0, 0, 255, 0].repeat(stride / 4 * height) };
        let mut planes = Vec::new();
        let fitted = fitted(picture(), 320, 180, &mut planes).unwrap();
        fitted
            .read(|planes| {
                let luma = |x: usize, y: usize| planes.first[y * planes.first_stride + x];
                assert_eq!((planes.width, planes.height), (320, 180));
                assert!(luma(160, 90).abs_diff(81) < 3 && luma(160, 10) < 20 && luma(160, 170) < 20);
                let red = planes.second[45 * planes.second_stride + 161];
                assert!(red > 230, "{red}");
            })
            .unwrap();
        let small = shrink(&picture(), 80, 20);
        assert_eq!(small.len(), 80 * 20 * 4);
        assert!(small.chunks_exact(4).all(|pixel| pixel == [255, 0, 0, 255]));
    }

    #[test]
    fn a_broken_encoder_is_replaced_without_waiting() {
        let settings = Settings::new(SourceId::Display(1), (640, 360), crate::StreamQuality { max_height: 360, fps: 60 }, false).unwrap();
        let (send, mut frames) = tokio::sync::mpsc::channel(8);
        let outlet = Arc::new(Outlet {
            send,
            ready: Arc::new(AtomicBool::new(true)),
            keyframe: Arc::new(AtomicBool::new(false)),
            stats: Arc::default(),
            origin: Instant::now(),
            broken: AtomicBool::new(false),
            hardware: AtomicBool::new(true),
        });
        let mut encoder = Encoder::new(settings, 1_000_000, &outlet).unwrap();
        encoder.encode(settings, &grey(settings, 60), Duration::ZERO, true, &outlet).unwrap();
        let Encoder::VideoToolbox { encoder: running, state, .. } = &mut encoder else { panic!("no VideoToolbox") };
        running.flush();
        assert!(frames.try_recv().unwrap().keyframe);
        state.failed.store(true, Ordering::Release);
        let state = state.clone();
        assert!(encoder.broken(Instant::now()));
        encoder.encode(settings, &grey(settings, 62), Duration::from_millis(100), false, &outlet).unwrap();
        encoder.abandon();
        assert!(state.dead.load(Ordering::Acquire));
        let mut next = Encoder::new(settings, 1_000_000, &outlet).unwrap();
        assert!(!next.broken(Instant::now()));
        next.encode(settings, &grey(settings, 64), Duration::from_millis(200), true, &outlet).unwrap();
        if let Encoder::VideoToolbox { encoder, .. } = &mut next {
            encoder.flush();
        }
        let mut last = None;
        while let Ok(frame) = frames.try_recv() {
            last = Some(frame);
        }
        assert!(last.is_some_and(|frame| frame.keyframe && frame.timestamp == 18_000));
    }
}
