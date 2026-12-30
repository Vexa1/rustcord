//! Plays a video file or address with AVFoundation: it streams, decodes on the
//! video hardware, plays the sound and keeps both in step. The pictures are
//! handed over in the graphics card's memory.
use crate::{cf::Ref, PixelBuffer};
use block2::RcBlock;
use objc2::encode::{Encoding, RefEncode};
use objc2::rc::{autoreleasepool, Allocated, Retained};
use objc2::runtime::{AnyObject, Bool};
use objc2::{class, msg_send};
use objc2_core_media::{CMTime, CMTimeFlags};
use objc2_foundation::NSString;
use std::cell::Cell;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

/// Pictures are fetched this much (seconds) before their time: they still have to be
/// painted, and the display shows them at its next turn.
const LEAD: f64 = 0.008;

#[link(name = "AVFoundation", kind = "framework")]
extern "C" {
    static AVAudioTimePitchAlgorithmTimeDomain: Ref;
}

#[link(name = "QuartzCore", kind = "framework")]
extern "C" {
    fn CACurrentMediaTime() -> f64;
}

/// What a `CVPixelBufferRef` points to, for Objective-C's type checks.
#[repr(C)]
struct CVBuffer {
    _opaque: [u8; 0],
}

// SAFETY: how Core Video's header has it.
unsafe impl RefEncode for CVBuffer {
    const ENCODING_REF: Encoding = Encoding::Pointer(&Encoding::Struct("__CVBuffer", &[]));
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum State {
    Loading,
    Ready,
    /// With macOS's own words for why.
    Failed(String),
}

fn seconds(time: CMTime) -> Option<f64> {
    let (value, scale, flags) = (time.value, time.timescale, time.flags);
    // (Valid, and neither infinite nor unknown.)
    (flags.0 & 0b11101 == 1 && scale > 0).then(|| value as f64 / f64::from(scale))
}

fn moment(seconds: f64) -> CMTime {
    CMTime { value: (seconds.max(0.0) * 600_000.0) as i64, timescale: 600_000, flags: CMTimeFlags(1), epoch: 0 }
}

/// An `NSURL` for an https address or a file's path.
pub(crate) fn url(source: &str) -> Option<Retained<AnyObject>> {
    let text = NSString::from_str(source);
    // SAFETY: NSURL's constructors, with a string.
    unsafe {
        if source.starts_with("https://") || source.starts_with("http://") {
            msg_send![class!(NSURL), URLWithString: &*text]
        } else {
            msg_send![class!(NSURL), fileURLWithPath: &*text]
        }
    }
}

/// A video that is playing or paused. It belongs to the thread that opened it.
pub struct Player {
    player: Retained<AnyObject>,
    item: Retained<AnyObject>,
    output: Retained<AnyObject>,
    /// Jumps under way.
    seeks: Arc<AtomicUsize>,
    /// The last change of RustCord's own output it has followed.
    output_seen: Cell<u32>,
}

impl Drop for Player {
    fn drop(&mut self) {
        autoreleasepool(|_| {
            // SAFETY: stops the player and lets go of the file.
            unsafe {
                let _: () = msg_send![&*self.player, pause];
                let _: () = msg_send![&*self.item, removeOutput: &*self.output];
                let _: () = msg_send![&*self.player, replaceCurrentItemWithPlayerItem: None::<&AnyObject>];
            }
        });
    }
}

impl Player {
    /// Opens `source`, an https address or a file's path. It is paused.
    pub fn open(source: &str) -> Option<Self> {
        autoreleasepool(|_| {
            let url = url(source)?;
            // SAFETY: plain constructors, each given objects of the types it takes; a
            // dictionary of Core Foundation is one of Foundation's.
            unsafe {
                let item: Option<Retained<AnyObject>> = msg_send![class!(AVPlayerItem), playerItemWithURL: &*url];
                let item = item?;
                let wanted = PixelBuffer::wanted();
                let output: Allocated<AnyObject> = msg_send![class!(AVPlayerItemVideoOutput), alloc];
                let output: Option<Retained<AnyObject>> = msg_send![output, initWithPixelBufferAttributes: wanted.0.cast::<AnyObject>()];
                let output = output?;
                // (Its pictures are asked for; the player needn't draw them anywhere.)
                let _: () = msg_send![&*output, setSuppressesPlayerRendering: Bool::YES];
                let _: () = msg_send![&*item, addOutput: &*output];
                // (Once, here: changing it later sets the sound up anew.)
                let _: () = msg_send![&*item, setAudioTimePitchAlgorithm: AVAudioTimePitchAlgorithmTimeDomain.cast::<AnyObject>()];
                let player: Option<Retained<AnyObject>> = msg_send![class!(AVPlayer), playerWithPlayerItem: &*item];
                let player = Self { player: player?, item, output, seeks: Arc::default(), output_seen: Cell::new(0) };
                player.follow_output();
                Some(player)
            }
        })
    }

    pub fn state(&self) -> State {
        autoreleasepool(|_| {
            // SAFETY: property reads.
            unsafe {
                let status: isize = msg_send![&*self.item, status];
                match status {
                    1 => State::Ready,
                    2 => {
                        let error: Option<Retained<AnyObject>> = msg_send![&*self.item, error];
                        let words: Option<Retained<NSString>> = error.and_then(|error| msg_send![&*error, localizedDescription]);
                        State::Failed(words.map_or_else(|| "macOS can't play it".into(), |words| words.to_string()))
                    }
                    _ => State::Loading,
                }
            }
        })
    }

    /// How long the video is (seconds), once known.
    pub fn duration(&self) -> Option<f64> {
        // SAFETY: a property read.
        seconds(unsafe { msg_send![&*self.item, duration] })
    }

    /// Where it is (seconds).
    pub fn position(&self) -> f64 {
        // SAFETY: a property read.
        seconds(unsafe { msg_send![&*self.player, currentTime] }).unwrap_or(0.0)
    }

    /// Plays at `speed` times its own (1: as recorded), voices at their own pitch. It begins
    /// with whatever has arrived, rather than once macOS expects no wait later on.
    pub fn play(&self, speed: f32) {
        // SAFETY: takes a float.
        unsafe { msg_send![&*self.player, playImmediatelyAtRate: speed.clamp(0.1, 4.0)] }
    }

    /// Goes `pictures` on (back, if negative) while paused: by the video's own pictures,
    /// however long each one lasts.
    pub fn step(&self, pictures: i32) {
        // SAFETY: takes an NSInteger.
        unsafe { msg_send![&*self.item, stepByCount: pictures as isize] }
    }

    /// Plays its sound where RustCord's own goes, which isn't the Mac's output while a
    /// stream listens in there (see [`crate::sound`]). To be called now and then.
    pub fn follow_output(&self) {
        let mut seen = self.output_seen.get();
        if let Some(output) = crate::sound::own_output(&mut seen) {
            let output = output.map(|uid| NSString::from_str(&uid));
            // SAFETY: a device's lasting name, or nil for the Mac's own output.
            unsafe { msg_send![&*self.player, setAudioOutputDeviceUniqueID: output.as_deref()] }
        }
        self.output_seen.set(seen);
    }

    pub fn pause(&self) {
        // SAFETY: takes nothing.
        unsafe { msg_send![&*self.player, pause] }
    }

    /// Whether it is meant to play: false once paused, and after its last picture.
    pub fn running(&self) -> bool {
        // SAFETY: a property read (0: paused, 1: waiting for data, 2: playing).
        let status: isize = unsafe { msg_send![&*self.player, timeControlStatus] };
        status != 0
    }

    /// Whether it waits for more of the video to arrive.
    pub fn waiting(&self) -> bool {
        // SAFETY: as above.
        let status: isize = unsafe { msg_send![&*self.player, timeControlStatus] };
        status == 1
    }

    /// Jump to exactly `at` (seconds). (Only once [`State::Ready`].)
    pub fn seek(&self, at: f64) {
        self.jump(at, 0.0);
    }

    /// Jump to about `at`, to the nearest picture that needs few others decoded: much
    /// faster than [`Self::seek`], for a slider being dragged.
    pub fn seek_near(&self, at: f64) {
        self.jump(at, 1.0);
    }

    fn jump(&self, at: f64, slack: f64) {
        self.seeks.fetch_add(1, Ordering::AcqRel);
        let seeks = self.seeks.clone();
        // (Called for each jump, also one that a later one replaced.)
        let done = RcBlock::new(move |_finished: Bool| {
            seeks.fetch_sub(1, Ordering::AcqRel);
        });
        let slack = moment(slack);
        // SAFETY: three valid times and a block of the type declared, which is copied.
        unsafe { msg_send![&*self.player, seekToTime: moment(at), toleranceBefore: slack, toleranceAfter: slack, completionHandler: &*done] }
    }

    /// Whether a jump is still under way.
    pub fn seeking(&self) -> bool {
        self.seeks.load(Ordering::Acquire) > 0
    }

    /// `volume`: 0 to 1.
    pub fn set_volume(&self, volume: f32) {
        // SAFETY: takes a float.
        unsafe { msg_send![&*self.player, setVolume: volume.clamp(0.0, 1.0)] }
    }

    /// The time (seconds) of the picture [`Self::picture`] looks for now.
    pub fn now(&self) -> Option<f64> {
        // SAFETY: the clock read is a plain function; the output converts it.
        seconds(unsafe { msg_send![&*self.output, itemTimeForHostTime: CACurrentMediaTime() + LEAD] })
    }

    /// The picture for now, if it is another than the last one, and its time (seconds).
    pub fn picture(&self) -> Option<(PixelBuffer, f64)> {
        autoreleasepool(|_| {
            // SAFETY: the output's own time goes back to it; the buffer comes with a
            // reference that is ours.
            unsafe {
                let now: CMTime = msg_send![&*self.output, itemTimeForHostTime: CACurrentMediaTime() + LEAD];
                let new: Bool = msg_send![&*self.output, hasNewPixelBufferForItemTime: now];
                if !new.as_bool() {
                    return None;
                }
                let mut shown = now;
                let buffer: *mut CVBuffer = msg_send![&*self.output, copyPixelBufferForItemTime: now, itemTimeForDisplay: &mut shown];
                if buffer.is_null() {
                    return None;
                }
                Some((PixelBuffer::owned(buffer as Ref), seconds(shown).unwrap_or(0.0)))
            }
        })
    }
}
