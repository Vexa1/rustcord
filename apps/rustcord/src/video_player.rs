//! Discord's inline video player, natively: video attachments and embeds that
//! carry a real video file (`embed.video.proxy_url`). The platform decoder
//! (Windows' Media Foundation; on Linux, GStreamer; on a Mac, AVFoundation,
//! which plays the sound itself) reads the video straight
//! from its address (streaming it, with range requests for seeking), so
//! playback starts without waiting for a download and the file is never held
//! in RustCord's memory. The picture is
//! decoded at real speed on one thread, the sound on another as the audio
//! output asks for it, and kept in step with the picture by its timestamps;
//! play / pause, seeking, mute and a window-filling mode are driven from the
//! chat.
//!
//! One video plays at a time, like Discord.

use crate::audio::AudioPlayer;
use crate::live::Live;
use eframe::egui::epaint::VideoImage;
use eframe::egui;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TryRecvError};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Largest frame kept (bigger videos are scaled down while decoding).
#[cfg(any(windows, target_os = "linux"))]
const MAX_W: usize = 1280;
#[cfg(any(windows, target_os = "linux"))]
const MAX_H: usize = 720;
/// Decoded sound waiting to be played: this many blocks at most (~0.5 s).
const AUDIO_QUEUE: usize = 24;
/// How far the sound may be from the picture (seconds) before it is put back in step.
const SYNC_SLACK: f64 = 0.15;
/// A video finished / paused this long is suspended: its decoding threads,
/// Windows' decoders and the sound output close, the picture it shows stays
/// (see [`VideoPlayer::suspend`]).
const SUSPEND_FINISHED: Duration = Duration::from_secs(10);
const SUSPEND_PAUSED: Duration = Duration::from_secs(30);

/// A block of decoded sound: (seek generation, where it starts in the video in seconds, samples).
type Block = (u64, f64, Vec<f32>);

#[derive(Default)]
struct Shared {
    /// The newest frame and its number.
    frame: Option<(u64, VideoImage)>,
    frames: u64,
    position: f64,
    duration: Option<f64>,
    loading: bool,
    finished: bool,
    /// A first frame has been shown (the sound may start).
    started: bool,
    error: Option<String>,
    /// The downloaded copy played from, when Windows couldn't stream the
    /// address (kept for a resume, see [`VideoPlayer::resume`]).
    local: Option<String>,
    /// The sound, once its format is known: (channels, rate, blocks).
    audio: Option<(u16, u32, Receiver<Block>)>,
}

#[derive(Default)]
struct Ctl {
    stop: AtomicBool,
    paused: AtomicBool,
    /// Position (seconds) the picture should jump to.
    seek: Mutex<Option<f64>>,
    /// Where the seek bar is being dragged (seconds), and when it last said so.
    #[cfg(target_os = "macos")]
    scrub: Mutex<Option<(f64, Instant)>>,
    /// Bumped on every seek: sound decoded for an older position is dropped.
    audio_gen: AtomicU64,
    /// Where the sound should resume: (seconds, generation). Set when the
    /// picture has caught up with a seek, so the two restart together.
    audio_seek: Mutex<Option<(f64, u64)>>,
    /// The picture's clock while it runs: at this instant it was at this
    /// position (seconds). The sound keeps itself in step with it. `None`
    /// while the picture isn't running (loading, paused, seeking, finished).
    clock: Mutex<Option<(Instant, f64)>>,
    /// What the sound plays at (an `f32`'s bits): macOS plays it itself.
    #[cfg(target_os = "macos")]
    volume: std::sync::atomic::AtomicU32,
    /// Pictures to go on (or back) by, while paused.
    #[cfg(target_os = "macos")]
    steps: std::sync::atomic::AtomicI32,
    /// How fast it plays, as an `f32`'s bits (0: as recorded, 1.0).
    speed: std::sync::atomic::AtomicU32,
    /// From the start again at the end.
    looped: AtomicBool,
    /// Bumped (and the waiting threads woken) whenever stop, pause or a
    /// seek changes: a paused or finished video's threads sleep on it
    /// instead of checking back every 10–30 ms.
    wakes: Mutex<u64>,
    woken: Condvar,
}

impl Ctl {
    /// Where the picture is now (seconds), while it is running.
    fn picture_now(&self) -> Option<f64> {
        let (at, secs) = (*self.clock.lock().ok()?)?;
        Some(secs + at.elapsed().as_secs_f64() * f64::from(self.speed()))
    }

    fn speed(&self) -> f32 {
        match self.speed.load(Ordering::Relaxed) {
            0 => 1.0,
            bits => f32::from_bits(bits),
        }
    }

    /// Tell the threads that stop, pause or a seek changed.
    fn wake(&self) {
        if let Ok(mut w) = self.wakes.lock() {
            *w = w.wrapping_add(1);
        }
        self.woken.notify_all();
    }

    /// Sleep for as long as `cond` holds, checking it again on every
    /// [`Self::wake`] (and once a second, in case one was missed). `cond`
    /// runs with the wake lock held, so a change made right after it was
    /// checked still wakes the thread.
    fn wait_while(&self, mut cond: impl FnMut() -> bool) {
        let Ok(mut w) = self.wakes.lock() else { return };
        while cond() {
            let seen = *w;
            match self.woken.wait_timeout_while(w, Duration::from_secs(1), |w| *w == seen) {
                Ok((g, _)) => w = g,
                Err(_) => return,
            }
        }
    }

    fn set_clock(&self, clock: Option<(Instant, f64)>) {
        if let Ok(mut c) = self.clock.lock() {
            *c = clock;
        }
    }
}

pub struct VideoState {
    pub playing: bool,
    pub loading: bool,
    pub position: f64,
    pub duration: Option<f64>,
    pub error: Option<String>,
}

pub struct VideoPlayer {
    pub url: String,
    shared: Arc<Mutex<Shared>>,
    ctl: Arc<Ctl>,
    pub texture: Option<egui::TextureHandle>,
    live: Live,
    sink: Option<rodio::Player>,
    audio_started: bool,
    pub muted: bool,
    /// The volume slider (0–1); muting leaves it as it is.
    pub volume: f32,
    /// Fill the window (Discord's full-screen button).
    pub fullscreen: bool,
    /// The newest picture (shared with the texture, not a copy), for "Save This Frame".
    still: Option<VideoImage>,
    ctx: egui::Context,
    /// Since when it has been paused or finished (`None` while it plays).
    idle_since: Option<Instant>,
    /// Suspended: nothing runs; what it showed when it stopped, whether it
    /// had played to the end, and its downloaded copy (if any).
    suspended: Option<(VideoState, bool, Option<String>)>,
}

impl Drop for VideoPlayer {
    fn drop(&mut self) {
        self.ctl.stop.store(true, Ordering::Relaxed);
        self.ctl.wake();
        if let Some(s) = self.sink.take() {
            s.stop();
        }
    }
}

/// A new frame, for `secs` into the video: onto the screen.
fn show(shared: &Mutex<Shared>, ctx: &egui::Context, live: &Live, image: VideoImage, secs: f64) {
    let Ok(mut s) = shared.lock() else { return };
    // (Around the picture: the spinner, the play button.)
    let around = s.loading || !s.started;
    s.loading = false;
    s.started = true;
    s.position = secs;
    s.frames += 1;
    let seq = s.frames;
    s.frame = Some((seq, image.clone()));
    drop(s);
    live.arrived(ctx, Some(image), seq);
    if around {
        ctx.request_repaint();
    }
}

#[cfg(any(windows, target_os = "linux"))]
fn fit(frame: &crate::video::FrameRows) -> VideoImage {
    crate::video::fit_video(frame, MAX_W, MAX_H)
}

/// A frame this late (seconds) isn't shown any more: the next one is nearer
/// to what the sound is at.
const LATE: f64 = 0.08;
/// But the picture never stands still for longer than this (seconds).
const STILL: f64 = 0.25;
/// This far behind (seconds) even so, decoding alone takes too long: the
/// picture jumps ahead to where the sound is.
const TOO_FAR: f64 = 2.0;
/// A frame that took this long (seconds) to come was waited for, not decoded.
const STALL: f64 = 1.0;

/// What to do with a frame that has been decoded.
#[derive(Debug, PartialEq)]
enum Arrival {
    Show,
    /// Not shown: before the place a seek goes to, or too late.
    Skip,
    /// Shown, as the first after a wait for the download.
    Stalled,
}

/// Keeps the picture at real speed. Frames wait for their time; when they
/// come out of the decoder later than that (a 4K or 60 fps recording on a
/// slow processor), late ones are left out, as browsers do. Showing every
/// frame however late made such videos play in slow motion.
struct Pace {
    /// (wall clock, video time) that frames are paced against.
    clock: std::cell::Cell<Option<(Instant, f64)>>,
    /// Frames before this are decoded but not shown (after a seek).
    skip_until: std::cell::Cell<f64>,
    /// The newest frame shown: when, and its time in the video.
    last: std::cell::Cell<Option<(Instant, f64)>>,
    /// When the frame before was done with (`None` after a pause or a seek).
    before: std::cell::Cell<Option<Instant>>,
    duration: std::cell::Cell<Option<f64>>,
    /// How far behind the picture may fall before it jumps ahead.
    patience: std::cell::Cell<f64>,
    jump: std::cell::Cell<Option<f64>>,
    /// The next frame is the first one after a jump.
    jumped: std::cell::Cell<bool>,
    /// Seconds of video in a second.
    speed: std::cell::Cell<f64>,
}

impl Default for Pace {
    fn default() -> Self {
        Self {
            clock: Default::default(),
            skip_until: Default::default(),
            last: Default::default(),
            before: Default::default(),
            duration: Default::default(),
            patience: std::cell::Cell::new(TOO_FAR),
            jump: Default::default(),
            jumped: Default::default(),
            speed: std::cell::Cell::new(1.0),
        }
    }
}

impl Pace {
    /// The frame for `secs` has come out of the decoder.
    fn arrived(&self, secs: f64, now: Instant) -> Arrival {
        let waited = self.before.take().map_or(0.0, |b| (now - b).as_secs_f64());
        let landed = self.jumped.take();
        if !landed && secs + 0.02 < self.skip_until.get() {
            return Arrival::Skip;
        }
        let Some((t0, s0)) = self.clock.get() else {
            self.clock.set(Some((now, secs)));
            return Arrival::Show;
        };
        if waited > STALL {
            self.clock.set(Some((now, secs)));
            return Arrival::Stalled;
        }
        let behind = (now - t0).as_secs_f64() * self.speed.get() - (secs - s0);
        if landed {
            // (Landed on a picture already shown, the jump cost time and won
            // none: leave the next one for much later.)
            let forward = secs > self.skip_until.get();
            self.patience.set(if forward { behind + TOO_FAR } else { behind * 2.0 + TOO_FAR });
            if !forward {
                return Arrival::Skip;
            }
        }
        if behind <= LATE {
            self.patience.set(TOO_FAR);
            return Arrival::Show;
        }
        if behind > self.patience.get() {
            // (Not into the last moments: the end is as near.)
            let to = secs + behind;
            if self.duration.get().is_some_and(|d| to < d - 1.0) {
                self.jump.set(Some(to));
                return Arrival::Skip;
            }
            self.patience.set(f64::INFINITY);
        }
        if self.last.get().is_some_and(|(at, _)| (now - at).as_secs_f64() < STILL) {
            Arrival::Skip
        } else {
            Arrival::Show
        }
    }

    /// The frame before the next one is done with.
    fn done(&self, now: Instant) {
        self.before.set(Some(now));
    }

    fn shown(&self, secs: f64, now: Instant) {
        self.last.set(Some((now, secs)));
        self.done(now);
    }

    /// After a pause: the next frame starts the clock again.
    fn restart(&self) {
        self.clock.set(None);
        self.before.set(None);
        self.patience.set(TOO_FAR);
    }

    /// You jumped to `secs`.
    fn sought(&self, secs: f64) {
        self.restart();
        self.skip_until.set(secs);
        self.last.set(None);
        self.jump.set(None);
        self.jumped.set(false);
    }

    /// Where the decoder should jump to, if the picture is too far behind.
    /// The clock runs on: the sound is there already.
    fn jump_ahead(&self) -> Option<f64> {
        let to = self.jump.take()?;
        self.skip_until.set(self.last.get().map_or(0.0, |(_, secs)| secs));
        self.before.set(None);
        self.jumped.set(true);
        Some(to)
    }
}

/// What to do with the next block of sound.
#[derive(Debug, PartialEq)]
enum Step {
    /// In step: play it.
    Play,
    /// The picture is this far (seconds) past the block's start: play only what comes after.
    Skip(f64),
    /// The block is ahead of the picture: silence until its time.
    Wait,
}

/// `behind`: how far the picture is past the block's start (seconds; negative: the block is still to come).
/// Within [`SYNC_SLACK`] the sound simply plays on. Further off, it is put back in step exactly, and
/// `exact` says such a correction is under way (or the sound is just starting): then any gap is closed.
fn step(behind: f64, exact: bool) -> Step {
    let slack = if exact { 0.0 } else { SYNC_SLACK };
    if behind > slack {
        Step::Skip(behind)
    } else if behind < -slack {
        Step::Wait
    } else {
        Step::Play
    }
}

/// The video's sound as an audio source: blocks arrive from the decoding
/// thread; silence while none is ready (never blocking the audio output),
/// and blocks decoded before the latest seek are skipped. It also keeps the
/// sound in step with the picture: what the picture has already passed is
/// cut, and a block that is ahead of it waits for its time.
struct StreamSource {
    rx: Receiver<Block>,
    ctl: Arc<Ctl>,
    current: std::vec::IntoIter<f32>,
    channels: rodio::ChannelCount,
    rate: rodio::SampleRate,
    /// A block that is ahead of the picture, kept until its time.
    held: Option<Block>,
    /// The sound is being put back in step exactly (see [`step`]).
    exact: bool,
    /// The generation of the sound playing.
    gen: u64,
    /// For the speeds other than its own, and the last one played at.
    stretch: crate::stretch::Stretch,
    speed: f32,
}

impl StreamSource {
    /// A moment of silence, in whole frames so the channels stay in step.
    fn silence(&self) -> std::vec::IntoIter<f32> {
        vec![0.0; self.channels.get() as usize * 256].into_iter()
    }
}

impl Iterator for StreamSource {
    type Item = f32;

    fn next(&mut self) -> Option<f32> {
        loop {
            if let Some(s) = self.current.next() {
                return Some(s);
            }
            let (gen, at, mut block) = match self.held.take() {
                Some(b) => b,
                None => match self.rx.try_recv() {
                    Ok(b) => b,
                    // Nothing decoded yet: a moment of silence.
                    Err(TryRecvError::Empty) => {
                        self.current = self.silence();
                        continue;
                    }
                    Err(TryRecvError::Disconnected) => return None,
                },
            };
            if gen != self.ctl.audio_gen.load(Ordering::Relaxed) {
                continue;
            }
            // The sound restarts (a seek): line it up exactly.
            if gen != self.gen {
                self.gen = gen;
                self.exact = true;
                self.stretch.clear();
            }
            // (No clock: the picture isn't running, the sound plays as it comes.)
            match self.ctl.picture_now().map_or(Step::Play, |now| step(now - at, self.exact)) {
                Step::Play => {}
                Step::Skip(secs) => {
                    let frames = (secs * self.rate.get() as f64) as usize;
                    block.drain(..frames.saturating_mul(self.channels.get() as usize).min(block.len()));
                }
                Step::Wait => {
                    self.exact = true;
                    self.held = Some((gen, at, block));
                    self.current = self.silence();
                    continue;
                }
            }
            // A block cut whole: the next ones are cut too, until one reaches the picture.
            self.exact = block.is_empty();
            let speed = self.ctl.speed();
            if std::mem::replace(&mut self.speed, speed) != speed {
                self.stretch.clear();
            }
            self.current = if speed == 1.0 { block } else { self.stretch.feed(&block, speed) }.into_iter();
        }
    }
}

impl rodio::Source for StreamSource {
    fn current_span_len(&self) -> Option<usize> {
        None
    }

    fn channels(&self) -> rodio::ChannelCount {
        self.channels
    }

    fn sample_rate(&self) -> rodio::SampleRate {
        self.rate
    }

    fn total_duration(&self) -> Option<Duration> {
        None
    }
}

impl VideoPlayer {
    /// Start playing `url`.
    pub fn start(ctx: &egui::Context, url: String, muted: bool, volume: f32) -> Self {
        Self::launch(ctx, url, muted, volume, None, false, None, (1.0, false))
    }

    /// Open `url` ahead of the click that plays it: it stands at its first picture, with the
    /// beginning of the video already there.
    pub fn ready(ctx: &egui::Context, url: String) -> Self {
        Self::launch(ctx, url, false, 1.0, None, true, None, (1.0, false))
    }

    /// Start playing one that was made [`ready`](Self::ready).
    pub fn begin(&mut self, muted: bool, volume: f32) {
        (self.muted, self.volume) = (muted, volume.clamp(0.0, 1.0));
        self.apply_volume();
        self.toggle();
    }

    /// Start playing `url` (from its downloaded copy `local`, if there is
    /// one), from `at` seconds and paused if asked. The position is set
    /// before the threads start, so the sound never begins from the start.
    #[allow(clippy::too_many_arguments)]
    fn launch(ctx: &egui::Context, url: String, muted: bool, volume: f32, at: Option<f64>, paused: bool, local: Option<String>, (speed, looped): (f32, bool)) -> Self {
        let shared = Arc::new(Mutex::new(Shared { loading: true, position: at.unwrap_or(0.0), local: local.clone(), ..Default::default() }));
        let ctl = Arc::new(Ctl::default());
        ctl.paused.store(paused, Ordering::Relaxed);
        ctl.speed.store(speed.to_bits(), Ordering::Relaxed);
        ctl.looped.store(looped, Ordering::Relaxed);
        if let Some(at) = at {
            ctl.audio_gen.store(1, Ordering::Relaxed);
            *ctl.seek.lock().unwrap_or_else(|e| e.into_inner()) = Some(at);
            *ctl.audio_seek.lock().unwrap_or_else(|e| e.into_inner()) = Some((at, 1));
        }
        let live = Live::default();
        let (sh, c, ctx2, u, l) = (shared.clone(), ctl.clone(), ctx.clone(), url.clone(), live.clone());
        let _ = std::thread::Builder::new().name("rustcord-video".into()).spawn(move || {
            if let Err(e) = run(&u, local, &sh, &c, &ctx2, &l) {
                if let Ok(mut s) = sh.lock() {
                    s.error = Some(e);
                    s.loading = false;
                }
                ctx2.request_repaint();
            }
        });
        let player = Self { url, shared, ctl, texture: None, live, sink: None, audio_started: false, muted, volume: volume.clamp(0.0, 1.0), fullscreen: false, still: None, ctx: ctx.clone(), idle_since: None, suspended: None };
        player.apply_volume();
        player
    }

    /// Whether it is suspended (nothing running, see [`Self::suspend`]).
    pub fn is_suspended(&self) -> bool {
        self.suspended.is_some()
    }

    /// Stop decoding a video that sits finished or paused: its two threads,
    /// Windows' video and sound decoders and the sound output all go, which
    /// is most of what a playing video holds. The texture keeps showing the
    /// picture it stopped at, and play or a seek starts it again from there
    /// ([`Self::resume`]).
    fn suspend(&mut self) {
        let mut st = self.state();
        st.playing = false;
        st.loading = false;
        let (finished, local) = self.shared.lock().map(|s| (s.finished, s.local.clone())).unwrap_or_default();
        self.ctl.stop.store(true, Ordering::Relaxed);
        self.ctl.wake();
        if let Some(s) = self.sink.take() {
            s.stop();
        }
        log::info!("video: idle, suspended at {:.1} s ({})", st.position, crate::net_images::log_url(&self.url));
        self.suspended = Some((st, finished, local));
        self.idle_since = None;
    }

    /// A suspended video, running again at `at` (seconds), paused or not,
    /// from the copy it had downloaded if it had to.
    fn resume(&mut self, at: f64, paused: bool, local: Option<String>) {
        let mut fresh = VideoPlayer::launch(&self.ctx, self.url.clone(), self.muted, self.volume, (at > 0.0).then_some(at), paused, local, (self.speed(), self.looped()));
        fresh.texture = self.texture.take();
        fresh.still = self.still.take();
        fresh.fullscreen = self.fullscreen;
        *self = fresh;
    }

    pub fn state(&self) -> VideoState {
        if let Some((st, _, _)) = &self.suspended {
            return VideoState { error: None, ..*st };
        }
        let s = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        VideoState {
            playing: !self.ctl.paused.load(Ordering::Relaxed) && !s.finished && s.error.is_none(),
            loading: s.loading,
            position: s.position,
            duration: s.duration,
            error: s.error.clone(),
        }
    }

    /// Once a frame: show the newest picture and keep the sound in step.
    pub fn pump(&mut self, ctx: &egui::Context, audio: &mut AudioPlayer) {
        if self.suspended.is_some() {
            return;
        }
        let st = self.state();
        if st.playing || st.loading || st.error.is_some() {
            self.idle_since = None;
        } else {
            let idle = self.idle_since.get_or_insert_with(Instant::now).elapsed();
            let finished = self.shared.lock().map(|s| s.finished).unwrap_or(false);
            let after = if finished { SUSPEND_FINISHED } else { SUSPEND_PAUSED };
            match after.checked_sub(idle) {
                Some(left) if !left.is_zero() => ctx.request_repaint_after(left),
                _ => {
                    self.suspend();
                    return;
                }
            }
        }
        let (frame, sound, started, finished) = {
            let mut s = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            (s.frame.take(), s.audio.take(), s.started, s.finished)
        };
        if let Some((seq, image)) = frame {
            self.still = Some(image.clone());
            self.live.upload(ctx, &mut self.texture, "rustcord-video", Some(image), seq);
        }
        if let Some((channels, rate, rx)) = sound {
            if let (Some(channels), Some(rate)) = (std::num::NonZero::new(channels), std::num::NonZero::new(rate)) {
                let source = StreamSource { rx, ctl: self.ctl.clone(), current: Vec::new().into_iter(), channels, rate, held: None, exact: true, gen: 0, stretch: crate::stretch::Stretch::new(usize::from(channels.get()), rate.get()), speed: 1.0 };
                match audio.open_source_sink(source) {
                    Ok(sink) => {
                        sink.set_volume(self.gain());
                        self.sink = Some(sink);
                        self.audio_started = false;
                    }
                    // No output device: picture only.
                    Err(e) => log::debug!("video: no audio for {}: {e}", crate::net_images::log_url(&self.url)),
                }
            }
        }
        if let Some(sink) = &self.sink {
            let paused = self.ctl.paused.load(Ordering::Relaxed);
            if started && !self.audio_started && !paused {
                self.audio_started = true;
                sink.play();
            }
            // follow the videos state every frame, not just on the edges
            // otherwise a replay/seek after the end gets repaused by the stale finished flag and never resumes
            if self.audio_started {
                let want_paused = paused || finished;
                if want_paused != sink.is_paused() {
                    if want_paused {
                        sink.pause();
                    } else {
                        sink.play();
                    }
                }
            }
        }
    }

    /// Play / pause (a finished video starts over).
    pub fn toggle(&mut self) {
        if let Some((st, finished, local)) = self.suspended.take() {
            self.resume(if finished { 0.0 } else { st.position }, false, local);
            return;
        }
        let finished = self.shared.lock().map(|s| s.finished).unwrap_or(false);
        if finished {
            // clear it now so pump() doesnt repause the sound in the gap before the video thread notices the seek
            if let Ok(mut s) = self.shared.lock() {
                s.finished = false;
            }
            self.ctl.paused.store(false, Ordering::Relaxed);
            self.seek_to(0.0);
            if let Some(s) = &self.sink {
                s.play();
            }
            return;
        }
        let paused = !self.ctl.paused.load(Ordering::Relaxed);
        self.ctl.paused.store(paused, Ordering::Relaxed);
        self.ctl.wake();
        // The picture's clock stops with it (a new one starts at the next
        // frame shown).
        if paused {
            self.ctl.set_clock(None);
        }
        if let Some(s) = self.sink.as_ref().filter(|_| self.audio_started) {
            if paused {
                s.pause();
            } else {
                s.play();
            }
        }
    }

    /// How fast it plays (1: as recorded).
    pub fn speed(&self) -> f32 {
        self.ctl.speed()
    }

    pub fn set_speed(&mut self, speed: f32) {
        self.ctl.speed.store(speed.clamp(0.25, 4.0).to_bits(), Ordering::Relaxed);
        self.ctl.wake();
    }

    pub fn looped(&self) -> bool {
        self.ctl.looped.load(Ordering::Relaxed)
    }

    pub fn set_looped(&mut self, looped: bool) {
        self.ctl.looped.store(looped, Ordering::Relaxed);
    }

    /// The picture it stands at, and where in the video that is (seconds).
    pub fn still(&self) -> Option<(VideoImage, f64)> {
        Some((self.still.clone()?, self.state().position))
    }

    /// `secs` on from where it is (back, if negative), playing or paused as it was.
    pub fn skip(&mut self, secs: f64) {
        let st = self.state();
        let Some(d) = st.duration.filter(|d| *d > 0.0) else { return };
        // (Not onto the very end, which would stop it.)
        self.seek(((st.position + secs).clamp(0.0, (d - 0.05).max(0.0)) / d) as f32);
    }

    /// How far the arrow keys go (seconds): five, but in a short video a twelfth of it, so
    /// that a key never jumps over the whole of it.
    pub fn arrow_step(&self) -> f64 {
        arrow_step(self.state().duration)
    }

    /// `pictures` on from the one it stands at (back, if negative), pausing it first.
    pub fn step(&mut self, pictures: i32) {
        if pictures == 0 {
            return;
        }
        if self.state().playing {
            self.toggle();
        }
        // (Suspended, or on another system: by the usual length of a picture.)
        #[cfg(target_os = "macos")]
        if self.suspended.is_none() && !self.shared.lock().is_ok_and(|s| s.finished) {
            self.ctl.steps.fetch_add(pictures, Ordering::Relaxed);
            self.ctl.wake();
            return;
        }
        self.skip(f64::from(pictures) / 30.0);
    }

    /// Jump to `fraction` (0–1) of the video.
    pub fn seek(&mut self, fraction: f32) {
        if let Some((st, finished, local)) = self.suspended.take() {
            let Some(d) = st.duration else {
                self.suspended = Some((st, finished, local));
                return;
            };
            // Seeking a stopped video shows that picture and stays paused.
            self.resume(d * fraction.clamp(0.0, 1.0) as f64, true, local);
            return;
        }
        let Some(d) = self.shared.lock().ok().and_then(|s| s.duration) else { return };
        self.seek_to(d * fraction.clamp(0.0, 1.0) as f64);
    }

    /// The seek bar is being dragged over `fraction`: show about what is there.
    #[cfg(target_os = "macos")]
    pub fn scrub(&mut self, fraction: f32) {
        let Some(d) = self.shared.lock().ok().and_then(|s| s.duration) else { return };
        if let Ok(mut s) = self.ctl.scrub.lock() {
            *s = Some((d * f64::from(fraction.clamp(0.0, 1.0)), Instant::now()));
        }
        self.ctl.wake();
    }

    fn seek_to(&mut self, secs: f64) {
        // The sound falls silent now and resumes when the picture gets there.
        self.ctl.audio_gen.fetch_add(1, Ordering::Relaxed);
        #[cfg(target_os = "macos")]
        if let Ok(mut s) = self.ctl.scrub.lock() {
            *s = None;
        }
        if let Ok(mut s) = self.ctl.seek.lock() {
            *s = Some(secs);
        }
        if let Ok(mut s) = self.shared.lock() {
            s.position = secs;
        }
        self.ctl.wake();
    }

    /// What the sound plays at: Discord's curve over the slider.
    fn gain(&self) -> f32 {
        if self.muted {
            0.0
        } else {
            crate::audio::amplitude(self.volume)
        }
    }

    fn apply_volume(&self) {
        if let Some(s) = &self.sink {
            s.set_volume(self.gain());
        }
        #[cfg(target_os = "macos")]
        self.ctl.volume.store(self.gain().to_bits(), Ordering::Relaxed);
    }

    pub fn toggle_mute(&mut self) {
        self.muted = !self.muted;
        // Unmuting a slider pulled all the way down brings the sound back.
        if !self.muted && self.volume <= 0.0 {
            self.volume = 1.0;
        }
        self.apply_volume();
    }

    /// The volume slider: at the bottom it mutes, anywhere above unmutes.
    pub fn set_volume(&mut self, volume: f32) {
        self.volume = volume.clamp(0.0, 1.0);
        self.muted = self.volume <= 0.0;
        self.apply_volume();
    }
}

fn arrow_step(duration: Option<f64>) -> f64 {
    duration.map_or(5.0, |d| (d / 12.0).clamp(0.1, 5.0))
}

#[test]
fn arrows_go_by_the_videos_length() {
    assert_eq!([None, Some(600.0), Some(60.0), Some(6.0), Some(0.5)].map(arrow_step), [5.0, 5.0, 5.0, 0.5, 0.1]);
}

/// Where downloaded copies go when a video can't be streamed.
fn temp_dir() -> Option<std::path::PathBuf> {
    Some(crate::paths::cache_dir()?.join("video-tmp"))
}

/// Remove leftover downloaded copies (at start, and before a new one).
pub fn clear_temp() {
    if let Some(dir) = temp_dir() {
        crate::cache::remove_tree(&dir);
    }
}

/// A downloaded copy stops here (Discord's biggest uploads are 500 MB).
const MAX_VIDEO_DOWNLOAD: u64 = 1024 * 1024 * 1024;

/// The temporary copy's extension: the link's, when it is a video format
/// Windows plays (it picks the reader by it), else mp4. Never anything else.
pub(crate) fn video_extension(url: &str) -> &'static str {
    let ext = url.split(['?', '#']).next().and_then(|p| p.rsplit('.').next()).unwrap_or_default().to_ascii_lowercase();
    ["mp4", "m4v", "mov", "webm", "mkv", "avi"].into_iter().find(|e| *e == ext).unwrap_or("mp4")
}

/// Why a video couldn't be downloaded.
enum DownloadError {
    /// Its address answered 404 or 410: the file is gone (a deleted post,
    /// or a link that expired at the site Discord's proxy fetches from).
    Gone,
    Failed(String),
}

impl From<String> for DownloadError {
    fn from(e: String) -> Self {
        Self::Failed(e)
    }
}

impl From<&str> for DownloadError {
    fn from(e: &str) -> Self {
        Self::Failed(e.to_string())
    }
}

/// Download `url` to a temporary file, in pieces (never whole in memory).
fn download_to_file(url: &str, stop: &AtomicBool) -> Result<String, DownloadError> {
    use std::io::Write;
    let dir = temp_dir().ok_or("no cache folder")?;
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let path = dir.join(format!("{:016x}.{}", rand::random::<u64>(), video_extension(url)));
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| e.to_string())?;
    // (Errors without the address: attachment links are signed.)
    rt.block_on(async {
        let r = reqwest::get(url).await.map_err(|e| e.without_url().to_string())?;
        if matches!(r.status(), reqwest::StatusCode::NOT_FOUND | reqwest::StatusCode::GONE) {
            return Err(DownloadError::Gone);
        }
        let mut r = r.error_for_status().map_err(|e| e.without_url().to_string())?;
        let mut file = std::fs::File::create(&path).map_err(|e| e.to_string())?;
        let mut written = 0u64;
        while let Some(piece) = r.chunk().await.map_err(|e| e.without_url().to_string())? {
            if stop.load(Ordering::Relaxed) {
                return Err(DownloadError::Failed("stopped".to_string()));
            }
            written += piece.len() as u64;
            if written > MAX_VIDEO_DOWNLOAD {
                return Err(DownloadError::Failed("the video is too big to download".to_string()));
            }
            file.write_all(&piece).map_err(|e| e.to_string())?;
        }
        Ok::<(), DownloadError>(())
    })?;
    Ok(path.to_string_lossy().into_owned())
}

fn run(url: &str, local: Option<String>, shared: &Arc<Mutex<Shared>>, ctl: &Arc<Ctl>, ctx: &egui::Context, live: &Live) -> Result<(), String> {
    // (Nothing in macOS reads these: don't download one to find out.)
    #[cfg(target_os = "macos")]
    if let kind @ ("webm" | "mkv" | "avi") = video_extension(url) {
        return Err(crate::i18n::trf("Couldn't play the video: {e}", &[("e", &format!("macOS can't read .{kind} files"))]));
    }
    // Stream it; if Windows can't open the address itself, fall back to a
    // downloaded copy on disk (or the one already downloaded before a suspend).
    let mut source = local.unwrap_or_else(|| url.to_string());
    let mut audio_running = false;
    loop {
        if !audio_running {
            audio_running = true;
            spawn_audio(source.clone(), shared.clone(), ctl.clone(), ctx.clone());
        }
        match play_once(&source, shared, ctl, ctx, live) {
            Ok(()) => {}
            Err(e) => {
                let never_started = shared.lock().map(|s| !s.started).unwrap_or(false);
                if never_started && source == url && !ctl.stop.load(Ordering::Relaxed) {
                    log::info!("video: couldn't stream ({e}); downloading it instead");
                    clear_temp();
                    source = download_to_file(url, &ctl.stop).map_err(|e| match e {
                        DownloadError::Gone => crate::i18n::tr("This video is no longer available.").to_string(),
                        DownloadError::Failed(e) => crate::i18n::trf("Couldn't load the video: {e}", &[("e", &e)]),
                    })?;
                    if let Ok(mut s) = shared.lock() {
                        s.local = Some(source.clone());
                    }
                    audio_running = false;
                    continue;
                }
                return Err(crate::i18n::trf("Couldn't play the video: {e}", &[("e", &e)]));
            }
        }
        if ctl.stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        if ctl.looped.load(Ordering::Relaxed) {
            ctl.audio_gen.fetch_add(1, Ordering::Relaxed);
            if let Ok(mut s) = ctl.seek.lock() {
                s.get_or_insert(0.0);
            }
            continue;
        }
        // The end: wait for a replay (a seek).
        if let Ok(mut s) = shared.lock() {
            s.finished = true;
            s.loading = false;
        }
        ctl.set_clock(None);
        ctx.request_repaint();
        ctl.wait_while(|| !ctl.stop.load(Ordering::Relaxed) && !ctl.seek.lock().map(|s| s.is_some()).unwrap_or(false));
        if ctl.stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        if let Ok(mut s) = shared.lock() {
            s.finished = false;
        }
    }
}

/// The sound thread: decodes blocks into a small queue the audio output
/// drains; a full queue (paused, or simply ahead) makes it wait.
#[cfg(any(windows, target_os = "linux"))]
fn spawn_audio(source: String, shared: Arc<Mutex<Shared>>, ctl: Arc<Ctl>, ctx: egui::Context) {
    let _ = std::thread::Builder::new().name("rustcord-video-audio".into()).spawn(move || {
        let (tx, rx) = sync_channel::<Block>(AUDIO_QUEUE);
        let mut rx = Some(rx);
        let gen = std::cell::Cell::new(ctl.audio_gen.load(Ordering::Relaxed));
        let stopped = || ctl.stop.load(Ordering::Relaxed);
        let mut seek = || {
            let (secs, g) = ctl.audio_seek.lock().ok()?.take()?;
            gen.set(g);
            Some((secs * 10_000_000.0) as i64)
        };
        let mut on_format = |channels: u16, rate: u32| {
            if let (Some(rx), Ok(mut s)) = (rx.take(), shared.lock()) {
                s.audio = Some((channels, rate, rx));
                drop(s);
                ctx.request_repaint();
            }
        };
        let send = |tx: &SyncSender<Block>, mut block: Block| -> bool {
            // Wait for room without blocking for good (stop / seek stay prompt).
            loop {
                if stopped() {
                    return false;
                }
                match tx.try_send(block) {
                    Ok(()) => return true,
                    Err(std::sync::mpsc::TrySendError::Full(b)) => {
                        // A seek is waiting: this block is stale anyway.
                        if ctl.audio_seek.lock().map(|s| s.is_some()).unwrap_or(false) {
                            return true;
                        }
                        block = b;
                        // Paused, the queue stays full: sleep until play,
                        // a seek or stop rather than checking back.
                        ctl.wait_while(|| ctl.paused.load(Ordering::Relaxed) && !stopped() && !ctl.audio_seek.lock().map(|s| s.is_some()).unwrap_or(false));
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(std::sync::mpsc::TrySendError::Disconnected(_)) => return false,
                }
            }
        };
        let mut on_chunk = |ts: i64, pcm: Vec<f32>| {
            if stopped() {
                return false;
            }
            if pcm.is_empty() {
                return true;
            }
            send(&tx, (gen.get(), ts as f64 / 10_000_000.0, pcm))
        };
        if let Err(e) = crate::video::mp4_audio_stream(crate::video::MediaSrc::Url(&source), &mut seek, &mut on_format, &mut on_chunk) {
            log::warn!("video: no sound ({e})");
        }
    });
}

#[cfg(not(any(windows, target_os = "linux")))]
fn spawn_audio(_: String, _: Arc<Mutex<Shared>>, _: Arc<Ctl>, _: egui::Context) {}

/// Decode from the start (or the pending seek) to the end, at real speed.
#[cfg(any(windows, target_os = "linux"))]
fn play_once(source: &str, shared: &Arc<Mutex<Shared>>, ctl: &Arc<Ctl>, ctx: &egui::Context, live: &Live) -> Result<(), String> {
    use std::cell::Cell;
    let pace = Pace::default();
    // The sound restarts at the next frame shown (after a seek or a stall).
    let sync_audio = Cell::new(false);
    let stopped = || ctl.stop.load(Ordering::Relaxed);
    let seek_pending = || ctl.seek.lock().map(|s| s.is_some()).unwrap_or(false);
    let mut seek = || {
        let wanted = ctl.seek.lock().ok()?.take();
        let to = match wanted {
            Some(s) => {
                ctl.set_clock(None);
                pace.sought(s);
                sync_audio.set(true);
                s
            }
            None => pace.jump_ahead()?,
        };
        Some((to * 10_000_000.0) as i64)
    };
    let mut on_duration = |d: i64| {
        let secs = d as f64 / 10_000_000.0;
        pace.duration.set(Some(secs));
        if let Ok(mut s) = shared.lock() {
            s.duration = Some(secs);
        }
    };
    // Only frames that will be shown are converted and scaled (most of the
    // work on a big frame); the others come out empty.
    let scale = |frame: &crate::video::FrameRows| match pace.arrived(frame.at as f64 / 10_000_000.0, Instant::now()) {
        Arrival::Show => Some(fit(frame)),
        Arrival::Stalled => {
            // Frames had stopped coming (a slow download): the sound goes
            // back to where the picture was left.
            ctl.set_clock(None);
            ctl.audio_gen.fetch_add(1, Ordering::Relaxed);
            sync_audio.set(true);
            Some(fit(frame))
        }
        Arrival::Skip => None,
    };
    let mut on_frame = |ts: i64, img: Option<VideoImage>| {
        if stopped() {
            return false;
        }
        let Some(img) = img else {
            pace.done(Instant::now());
            return true;
        };
        let secs = ts as f64 / 10_000_000.0;
        if sync_audio.replace(false) {
            if let Ok(mut a) = ctl.audio_seek.lock() {
                *a = Some((secs, ctl.audio_gen.load(Ordering::Relaxed)));
            }
            ctl.wake();
        }
        // Another speed: the clock starts again from this frame.
        let speed = f64::from(ctl.speed());
        if pace.speed.replace(speed) != speed {
            pace.clock.set(Some((Instant::now(), secs)));
        }
        let Some((t0, s0)) = pace.clock.get() else { return true };
        // Wait for this frame's time (in short naps, so stop / seek are prompt).
        let due = Duration::from_secs_f64((secs - s0).max(0.0) / speed);
        while t0.elapsed() < due {
            if stopped() {
                return false;
            }
            if seek_pending() {
                return true;
            }
            std::thread::sleep((due - t0.elapsed().min(due)).min(Duration::from_millis(15)));
        }
        // The sound follows this clock (not while paused: it is paused too).
        if let Ok(mut c) = ctl.clock.lock() {
            *c = (!ctl.paused.load(Ordering::Relaxed)).then_some((t0, s0));
        }
        show(shared, ctx, live, img, secs);
        pace.shown(secs, Instant::now());
        // Paused: hold this frame.
        if ctl.paused.load(Ordering::Relaxed) {
            ctl.wait_while(|| ctl.paused.load(Ordering::Relaxed) && !stopped() && !seek_pending());
            pace.restart();
        }
        !stopped()
    };
    crate::video::mp4_frames_ctl(crate::video::MediaSrc::Url(source), &scale, &mut seek, &mut on_duration, &mut on_frame)
}

/// How long until the next picture is worth a look, when the video stands at `now` and its
/// last picture was for `last`, `gap` seconds after the one before (`None`: not known yet).
/// Slept through to just that moment, so each picture stays on screen equally long.
#[cfg(any(target_os = "macos", test))]
fn next_look(now: f64, last: Option<f64>, gap: Option<f64>, speed: f64) -> Duration {
    /// No display RustCord paints videos on needs more than about this many a second.
    const FASTEST: f64 = 1.0 / 62.0;
    let (Some(last), Some(gap)) = (last, gap) else { return Duration::from_millis(4) };
    let wait = (last + gap.max(FASTEST * speed) - now) / speed;
    // (Pausing and jumping are looked at in between.)
    Duration::from_secs_f64(wait.clamp(0.0015, 0.016))
}

/// macOS plays the video, sound and all, and keeps the two in step; its pictures stay in the
/// graphics card's memory. Here they are only fetched as their time comes.
#[cfg(target_os = "macos")]
fn play_once(source: &str, shared: &Arc<Mutex<Shared>>, ctl: &Arc<Ctl>, ctx: &egui::Context, live: &Live) -> Result<(), String> {
    use eframe::egui::epaint::VideoPixels;
    use macvideo::player::{Player, State};
    let stopped = || ctl.stop.load(Ordering::Relaxed);
    let seek_pending = || ctl.seek.lock().map(|s| s.is_some()).unwrap_or(false);
    macvideo::awake::urgent_thread();
    let player = Player::open(source).ok_or("macOS couldn't open it")?;
    let duration = loop {
        if stopped() {
            return Ok(());
        }
        match player.state() {
            State::Ready => break player.duration(),
            State::Failed(e) => return Err(e),
            State::Loading => std::thread::sleep(Duration::from_millis(10)),
        }
    };
    if let Ok(mut s) = shared.lock() {
        s.duration = duration;
    }
    // Whether the picture for where the video stands has come.
    let mut settled = false;
    let (mut playing, mut ran, mut volume, mut speed) = (false, false, None, 1.0);
    let mut last: Option<f64> = None;
    let mut gap: Option<f64> = None;
    let mut waiting_since: Option<Instant> = None;
    // Only while it plays: macOS then runs these naps to the moment.
    let mut awake = None;
    let mut scrubbed: Option<f64> = None;
    let mut sought = Instant::now();
    // The place the last exact jump goes to hasn't been reached.
    let mut jumping = false;
    while !stopped() {
        // The seek bar being dragged: one quick jump after the other, always to where it
        // is by then. (Let go of without a word, by its video scrolling away: forgotten.)
        let scrub = ctl.scrub.lock().ok().and_then(|s| *s).filter(|(_, at)| at.elapsed() < Duration::from_secs(1)).map(|(to, _)| to);
        // (Jumps by key come faster than pictures: each gets a moment to show its own.)
        let may_seek = !player.seeking() || sought.elapsed() > Duration::from_millis(250);
        if let Some(to) = may_seek.then(|| ctl.seek.lock().ok().and_then(|mut s| s.take())).flatten() {
            player.seek(to);
            sought = Instant::now();
            (settled, ran, last, jumping, scrubbed) = (false, false, None, true, None);
        } else if let Some(to) = scrub.filter(|to| !player.seeking() && scrubbed.is_none_or(|was| (was - to).abs() > 0.02)) {
            player.seek_near(to);
            (settled, ran, last, jumping, scrubbed) = (false, false, None, false, Some(to));
        }
        jumping &= player.seeking();
        let steps = ctl.steps.swap(0, Ordering::Relaxed);
        if steps != 0 && !playing {
            player.step(steps);
            settled = false;
        }
        player.follow_output();
        let wanted = ctl.volume.load(Ordering::Relaxed);
        if volume.replace(wanted) != Some(wanted) {
            player.set_volume(f32::from_bits(wanted));
        }
        let play = !ctl.paused.load(Ordering::Relaxed) && scrub.is_none();
        let faster = std::mem::replace(&mut speed, ctl.speed()) != speed;
        if play != playing || (play && faster && player.running()) {
            if play != playing {
                ran = false;
            }
            playing = play;
            if play {
                awake.get_or_insert_with(macvideo::awake::Awake::new);
                player.play(speed);
            } else {
                awake = None;
                player.pause();
            }
        }
        // (What still comes from before a jump isn't shown.)
        if let Some((picture, at)) = (!jumping && !seek_pending()).then(|| player.picture()).flatten() {
            settled = true;
            let image = VideoImage { size: [picture.width(), picture.height()], pixels: VideoPixels::Surface(picture), mirrored: false };
            show(shared, ctx, live, image, at);
            // (A picture left out makes one gap longer: the shortest is the video's own.)
            if let Some(new) = last.map(|last| at - last).filter(|new| *new > 0.001) {
                gap = Some(gap.map_or(new, |gap| if new > gap * 3.0 { new } else { gap.min(new) }));
            }
            last = Some(at);
        }
        if let State::Failed(e) = player.state() {
            return Err(e);
        }
        let running = player.running();
        ran |= running;
        if playing && ran && !running {
            if ctl.looped.load(Ordering::Relaxed) {
                player.seek(0.0);
                player.play(speed);
                (settled, ran, last, jumping) = (false, false, None, true);
                continue;
            }
            return Ok(());
        }
        // The spinner, when the download can't keep up (or a file has sound only and gets going).
        let waiting = playing && player.waiting();
        if !waiting {
            waiting_since = None;
        }
        let slow = waiting && waiting_since.get_or_insert_with(Instant::now).elapsed() > Duration::from_millis(300);
        let sound_only = !waiting && running && last.is_none() && player.position() > 0.3;
        if slow || sound_only {
            if let Ok(mut s) = shared.lock() {
                let loading = slow;
                if sound_only {
                    s.position = player.position();
                }
                if std::mem::replace(&mut s.loading, loading) != loading {
                    ctx.request_repaint();
                }
            }
        }
        if !playing && settled && scrub.is_none() {
            let scrubbing = || ctl.scrub.lock().is_ok_and(|s| s.is_some_and(|(_, at)| at.elapsed() < Duration::from_secs(1)));
            ctl.wait_while(|| ctl.paused.load(Ordering::Relaxed) && !stopped() && !seek_pending() && !scrubbing() && ctl.steps.load(Ordering::Relaxed) == 0);
        } else {
            std::thread::sleep(next_look(player.now().unwrap_or(0.0), last.filter(|_| running), gap, f64::from(speed)));
        }
    }
    Ok(())
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn play_once(_: &str, _: &Arc<Mutex<Shared>>, _: &Arc<Ctl>, _: &egui::Context, _: &Live) -> Result<(), String> {
    Err(crate::i18n::tr("Videos play on Windows only for now.").into())
}

/// Is this attachment a video Discord would play inline?
pub fn is_video(filename: &str, content_type: Option<&str>) -> bool {
    if content_type.is_some_and(|c| c.starts_with("video/")) {
        return true;
    }
    let f = filename.to_ascii_lowercase();
    [".mp4", ".mov", ".webm", ".m4v"].iter().any(|e| f.ends_with(e))
}

/// "1:05" / "1:02:03".
pub fn fmt_time(secs: f64) -> String {
    let s = secs.max(0.0) as u64;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_picture_is_looked_for_at_its_time() {
        let ms = |now, last, gap, speed| next_look(now, last, gap, speed).as_secs_f64() * 1000.0;
        // Nothing known yet: often.
        assert_eq!(ms(1.0, None, None, 1.0), 4.0);
        // 30 a second: in two naps, the second just as long as is left.
        assert_eq!(ms(1.0, Some(1.0), Some(1.0 / 30.0), 1.0), 16.0);
        assert!((ms(1.025, Some(1.0), Some(1.0 / 30.0), 1.0) - 8.33).abs() < 0.1);
        // Late: right away, without spinning.
        assert_eq!(ms(1.1, Some(1.0), Some(1.0 / 30.0), 1.0), 1.5);
        // 60 a second three times as fast: not all 180.
        assert!((ms(1.0, Some(1.0), Some(1.0 / 60.0), 3.0) - 16.0).abs() < 0.2);
        // Slowed down, there is more time for each.
        assert!((ms(1.01, Some(1.0), Some(1.0 / 60.0), 0.5) - 13.3).abs() < 0.1);
    }

    /// A mono sound at 100 samples a second, fed from `rx`.
    fn source(rx: Receiver<Block>, ctl: &Arc<Ctl>) -> StreamSource {
        let one = std::num::NonZero::new(1).unwrap();
        let rate = std::num::NonZero::new(100).unwrap();
        StreamSource { rx, ctl: ctl.clone(), current: Vec::new().into_iter(), channels: one, rate, held: None, exact: true, gen: 0, stretch: crate::stretch::Stretch::new(1, 100), speed: 1.0 }
    }

    /// A video whose frames take `work` seconds each to decode, and `fit`
    /// more to convert when they are shown: which are shown, and when.
    fn play(fps: f64, secs: f64, work: f64, fit: f64) -> Vec<(f64, f64)> {
        let pace = Pace::default();
        pace.duration.set(Some(secs));
        let start = Instant::now();
        let (mut now, mut at, mut shown) = (0.0, 0.0, Vec::new());
        while at < secs {
            if let Some(to) = pace.jump_ahead() {
                // (A key frame every two seconds.)
                at = (to / 2.0).floor() * 2.0;
            }
            now += work;
            let clock = |secs: f64| start + Duration::from_secs_f64(secs);
            if pace.arrived(at, clock(now)) == Arrival::Show {
                now += fit;
                let (t0, s0) = pace.clock.get().unwrap();
                now = now.max((t0 - start).as_secs_f64() + at - s0);
                pace.shown(at, clock(now));
                shown.push((now, at));
            } else {
                pace.done(clock(now));
            }
            at += 1.0 / fps;
        }
        shown
    }

    /// The most the picture was behind, and the longest it stood still.
    fn worst(shown: &[(f64, f64)]) -> (f64, f64) {
        let t0 = shown[0].0;
        (shown.iter().map(|(now, at)| now - t0 - at).fold(0.0, f64::max), shown.windows(2).map(|w| w[1].0 - w[0].0).fold(0.0, f64::max))
    }

    #[test]
    fn a_fast_computer_shows_every_frame() {
        let shown = play(60.0, 10.0, 0.004, 0.004);
        assert_eq!(shown.len(), 600);
        assert!(worst(&shown).0 < 0.02);
    }

    #[test]
    fn frames_too_slow_to_convert_are_left_out_and_the_video_keeps_its_speed() {
        // 60 fps, 10 ms to decode and 12 to convert: in slow motion if every
        // frame were shown (13 s for 10).
        let shown = play(60.0, 10.0, 0.010, 0.012);
        let (behind, still) = worst(&shown);
        assert!(behind < 0.15 && still < 0.1, "{behind} behind, still for {still}");
        assert!(shown.len() > 250, "{} shown", shown.len());
    }

    #[test]
    fn a_video_too_slow_to_decode_jumps_ahead_to_the_sound() {
        // 60 fps, 25 ms a frame: 60 s of video would take 90 to decode.
        let shown = play(60.0, 60.0, 0.025, 0.005);
        let (behind, still) = worst(&shown);
        assert!(behind < 5.0 && still < 0.6, "{behind} behind, still for {still}");
        assert!(shown.windows(2).all(|w| w[1].1 > w[0].1), "never back");
    }

    #[test]
    fn after_a_wait_for_the_download_the_video_goes_on_where_it_was() {
        let pace = Pace::default();
        let start = Instant::now();
        let at = |secs: f64| start + Duration::from_secs_f64(secs);
        assert_eq!(pace.arrived(0.0, at(0.0)), Arrival::Show);
        pace.shown(0.0, at(0.0));
        assert_eq!(pace.arrived(0.033, at(3.0)), Arrival::Stalled);
        pace.shown(0.033, at(3.0));
        assert_eq!(pace.arrived(0.066, at(3.01)), Arrival::Show);
        assert_eq!(pace.clock.get(), Some((at(3.0), 0.033)));
    }

    #[test]
    fn a_seek_shows_nothing_before_its_place() {
        let pace = Pace::default();
        let now = Instant::now();
        pace.sought(5.0);
        assert_eq!(pace.arrived(4.0, now), Arrival::Skip);
        assert_eq!(pace.arrived(5.0, now), Arrival::Show);
        assert_eq!(pace.jump_ahead(), None);
    }

    #[test]
    fn sound_close_to_the_picture_plays_on_and_further_off_is_put_back_in_step() {
        assert_eq!(step(0.1, false), Step::Play);
        assert_eq!(step(-0.1, false), Step::Play);
        assert_eq!(step(0.5, false), Step::Skip(0.5));
        assert_eq!(step(-0.5, false), Step::Wait);
        // While a correction is under way, any gap is closed.
        assert_eq!(step(0.01, true), Step::Skip(0.01));
        assert_eq!(step(-0.01, true), Step::Wait);
        assert_eq!(step(0.0, true), Step::Play);
    }

    #[test]
    fn a_sound_that_is_ready_late_starts_where_the_picture_is() {
        let (tx, rx) = sync_channel::<Block>(16);
        let ctl = Arc::new(Ctl::default());
        ctl.set_clock(Some((Instant::now(), 35.0)));
        for i in 0..5 {
            tx.send((0, i as f64 * 10.0, vec![(i + 1) as f32; 1000])).unwrap();
        }
        let mut src = source(rx, &ctl);
        // The three blocks before the picture are cut whole, the one it is in from where it is.
        assert_eq!(src.next(), Some(4.0));
        let next = src.by_ref().take(1000).find(|s| *s != 4.0);
        // The block at 40 s waits for the picture.
        assert_eq!(next, Some(0.0));
    }

    #[test]
    fn with_no_clock_the_sound_plays_as_it_comes() {
        let (tx, rx) = sync_channel::<Block>(16);
        let ctl = Arc::new(Ctl::default());
        for i in 0..5 {
            tx.send((0, i as f64 * 10.0, vec![(i + 1) as f32; 1000])).unwrap();
        }
        assert_eq!(source(rx, &ctl).next(), Some(1.0));
    }

    #[test]
    fn sound_from_before_a_seek_is_dropped() {
        let (tx, rx) = sync_channel::<Block>(16);
        let ctl = Arc::new(Ctl::default());
        ctl.audio_gen.store(1, Ordering::Relaxed);
        tx.send((0, 0.0, vec![1.0; 100])).unwrap();
        tx.send((1, 0.0, vec![2.0; 100])).unwrap();
        assert_eq!(source(rx, &ctl).next(), Some(2.0));
    }
}
