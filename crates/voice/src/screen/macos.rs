// RustCord's own (MIT OR Apache-2.0, like the rest of this crate). See crates/voice/NOTICE.md.
//! Screens and cameras on macOS, from 10.15 on. The screen capture (or the camera) puts each
//! picture into memory the video hardware shares, already in the stream's size and colours,
//! and the encoder and the preview take it from there: the processor never touches a pixel,
//! so neither RustCord's memory nor its processor time grows with the picture.
use super::{
    AudioChunk, BACKGROUND_PREVIEW, Change, IN_FRONT, EncodedFrame, KEYFRAME_SECONDS, MAX_ENCODED_BYTES, NativeSource, PREVIEW_WIDTH,
    PreviewPacer, Settings, Shared, SourceId, affordable_size, audio_macos, camera, encode_due, encode_yuv, on_beat,
    preview_size, software_rate_change,
};
use crate::{
    stats::{Counters, Engine},
    video_receive::Publisher,
};
use macvideo::{PixelBuffer, encode, screen};
use std::{
    any::Any,
    sync::{
        Arc, Condvar, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
        mpsc::Receiver,
    },
    time::{Duration, Instant},
};
use tokio::sync::mpsc::Sender;

const UNPLUGGED: &str = "That screen is no longer connected";
const WINDOWS: &str = "Only whole screens can be shared on macOS";
/// Newer macOS versions call their settings differently.
const DENIED: &str = "RustCord may not record the screen: allow it in System Settings → Privacy & Security → Screen Recording, then start RustCord again";
/// Pictures being encoded at once. An Intel Mac's video hardware hands each back two or
/// three pictures later; with fewer under way it would have to leave some out.
const AT_ONCE: usize = 4;
/// A screen that stands still is sent this many times more, this far apart: the first
/// picture after a change has to be coarse to be quick, these make its text sharp.
const SHARPEN: u32 = 4;
const SHARPEN_INTERVAL: Duration = Duration::from_millis(100);

fn display(id: SourceId) -> Result<screen::Display, &'static str> {
    let SourceId::Display(id) = id else { return Err(WINDOWS) };
    u32::try_from(id).ok().and_then(screen::display).ok_or(UNPLUGGED)
}

pub(super) fn sources() -> Vec<NativeSource> {
    let displays = screen::displays();
    displays
        .iter()
        .enumerate()
        .map(|(index, display)| NativeSource {
            id: SourceId::Display(u64::from(display.id)),
            name: format!("Screen {} ({} × {})", index + 1, display.width, display.height),
        })
        .collect()
}

pub(super) fn source_size(id: SourceId) -> Result<(u32, u32), &'static str> {
    display(id).map(|display| (display.width, display.height))
}

pub(super) fn thumbnail(id: SourceId, max_width: usize) -> Option<(usize, usize, Vec<u8>)> {
    let display = display(id).ok()?;
    let (width, height) = preview_size(display.width as usize, display.height as usize, max_width);
    screen::still(display.id, width, height).map(|rgba| (width, height, rgba))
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
            source => {
                let config = screen::Config {
                    display: display(source)?.id,
                    width: settings.width,
                    height: settings.height,
                    fps: settings.fps,
                    cursor: settings.cursor,
                };
                let closed = {
                    let ended = ended.clone();
                    move || ended.store(true, Ordering::Release)
                };
                Box::new(screen::Capture::start(config, put, closed).map_err(|error| {
                    if error == screen::DENIED && camera::at_least_macos(13) { DENIED } else { error }
                })?)
            }
        };
        Ok(Self { newest, ended, _source: source })
    }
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
    /// The hardware encoder gave up.
    failed: AtomicBool,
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
    VideoToolbox(encode::Encoder),
    OpenH264 {
        encoder: Box<openh264::encoder::Encoder>,
        bitrate: u32,
        /// Reused colour planes.
        chroma: Vec<u8>,
    },
}

impl Encoder {
    fn new(settings: Settings, bitrate: u32, outlet: &Arc<Outlet>) -> Result<Self, &'static str> {
        if crate::settings::video_hardware_acceleration() && !outlet.failed.load(Ordering::Acquire) {
            let config = encode::Config {
                width: settings.width,
                height: settings.height,
                fps: settings.fps,
                bit_rate: bitrate,
                keyframe_seconds: KEYFRAME_SECONDS,
            };
            let to = outlet.clone();
            match encode::Encoder::new(config, move |encoded| match encoded {
                Ok(encoded) => to.pass(encoded.data, encoded.keyframe, encoded.forced, encoded.at),
                Err(_) => to.failed.store(true, Ordering::Release),
            }) {
                Ok(encoder) => return Ok(Self::VideoToolbox(encoder)),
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
            Self::VideoToolbox(encoder) if encoder.hardware() => Engine::VideoToolboxHardware,
            Self::VideoToolbox(_) => Engine::VideoToolbox,
            Self::OpenH264 { .. } => Engine::OpenH264,
        }
    }

    fn busy(&self) -> usize {
        match self {
            Self::VideoToolbox(encoder) => encoder.busy(),
            Self::OpenH264 { .. } => 0,
        }
    }

    fn set_bitrate(&mut self, settings: Settings, target: u32) -> Result<(), &'static str> {
        match self {
            Self::VideoToolbox(encoder) => encoder.set_bit_rate(target),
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
            Self::VideoToolbox(encoder) => encoder.encode(picture, at, keyframe),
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
        failed: AtomicBool::new(false),
    });
    let mut capture = Capturing::start(settings, stop)?;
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
        } else if capture.ended.load(Ordering::Acquire) {
            return Err(if matches!(settings.source, SourceId::Camera(_)) {
                "The camera stopped; it may have been unplugged"
            } else {
                "The selected screen or window stopped sharing"
            });
        }
        let picture = capture.newest.take(SHARPEN_INTERVAL);
        if over() {
            break;
        }
        let now = Instant::now();
        let fresh = picture.is_some();
        if let Some(picture) = picture {
            waiting_since = None;
            latest = Some(picture);
        }
        let Some(picture) = &latest else {
            if waiting_since.is_some_and(|since| since.elapsed() > PATIENCE) {
                return Err("No screen frames received; check the selected source and screen recording permission");
            }
            continue;
        };
        // (Shown as it is captured, in the graphics card's memory: as often as it is sent.)
        let shown_every = Duration::from_secs_f64(0.9 / f64::from(settings.fps));
        let shown_every = if IN_FRONT.load(Ordering::Relaxed) { shown_every } else { shown_every.max(BACKGROUND_PREVIEW) };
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
        if outlet.failed.load(Ordering::Acquire) && matches!(encoding, Some(Encoder::VideoToolbox(_))) {
            log::warn!("stream: VideoToolbox gave up, using OpenH264");
            encoding = None;
            keyframe.store(true, Ordering::Release);
        }
        if fresh {
            sharpened = 0;
        } else if !keyframe.load(Ordering::Acquire) {
            if sharpened >= SHARPEN {
                continue;
            }
            sharpened += 1;
        }
        let due = if fresh && matches!(settings.source, SourceId::Display(_)) {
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
            if matches!(encoder, Encoder::OpenH264 { .. }) {
                return Err(error);
            }
            outlet.failed.store(true, Ordering::Release);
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
                failed: AtomicBool::new(!hardware),
            });
            let mut encoder = Encoder::new(settings, 1_000_000, &outlet).unwrap();
            assert_eq!(matches!(encoder, Encoder::VideoToolbox(_)), hardware);
            // Small steps: OpenH264 takes a jump in brightness for a new scene, and sends a key frame.
            let mut encode = |step: u64, keyframe: bool| {
                encoder.encode(settings, &grey(settings, 60 + step as u8 * 2), Duration::from_millis(step * 100), keyframe, &outlet).unwrap();
                if let Encoder::VideoToolbox(encoder) = &mut encoder {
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
            assert!(!outlet.failed.load(Ordering::Acquire) || !hardware);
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
        for source in sources() {
            let (width, height) = source_size(source.id).unwrap();
            assert!(source.name.contains(&format!("{width} × {height}")));
        }
        assert_eq!(source_size(SourceId::Window(1)), Err(WINDOWS));
    }
}
