// RustCord's own (MIT OR Apache-2.0, like the rest of this crate). See crates/voice/NOTICE.md.
//! What the Mac plays, for the shared screen, by RustCord's own sound device
//! (`macvideo::sound`). RustCord's own sound never goes there.
use super::{AudioChunk, MAX_AUDIO_SAMPLES};
use macvideo::sound::Tap;
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::sync::mpsc::Sender;

/// 10 ms of 48 kHz stereo at a time.
const CHUNK: usize = 960;
/// How often the Mac's output is looked at (other speakers may be plugged in).
const LOOK: Duration = Duration::from_millis(500);

/// How long after a failure it is tried again: macOS may still be asking whether RustCord may
/// use the microphone (which hearing any sound counts as), the sound device may be added
/// meanwhile, or the Mac's output may have changed.
const AGAIN: Duration = Duration::from_secs(2);

/// Stereo sound as 48 kHz chunks.
struct Feed {
    /// One per side, where the speakers run at another rate.
    resamplers: Option<[crate::mic::Resampler; 2]>,
    pending: Vec<f32>,
}

impl Feed {
    fn new(rate: u32) -> Self {
        let resamplers = crate::mic::Resampler::new(rate).zip(crate::mic::Resampler::new(rate));
        Self { resamplers: resamplers.map(|(left, right)| [left, right]), pending: Vec::with_capacity(MAX_AUDIO_SAMPLES) }
    }

    fn push(&mut self, samples: &[f32], mut chunk: impl FnMut(Vec<f32>)) {
        for frame in samples.chunks_exact(2) {
            let (left, right) = (frame[0], frame[1]);
            match &mut self.resamplers {
                None => self.pending.extend([left, right]),
                Some([lefts, rights]) => {
                    // (Both sides give equally many samples back at the same time.)
                    let at = self.pending.len();
                    lefts.process(left, |sample| self.pending.extend([sample, 0.0]));
                    let mut to = at + 1;
                    rights.process(right, |sample| {
                        if let Some(slot) = self.pending.get_mut(to) {
                            *slot = sample;
                        }
                        to += 2;
                    });
                }
            }
            if self.pending.len() >= CHUNK {
                chunk(self.pending.drain(..CHUNK).collect());
            }
        }
    }
}

/// Runs until dropped.
pub(super) struct Worker {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Worker {
    pub fn start(send: Sender<AudioChunk>, ready: Arc<AtomicBool>, epoch: Arc<AtomicU64>) -> Option<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let thread = std::thread::Builder::new()
            .name("rustcord-stream-sound".into())
            .spawn(move || {
                // (Tried again for as long as the share lasts: giving up after a while left a
                // share that was waiting for its permission or its sound device silent for good,
                // with nothing to say why. Each reason is logged once.)
                let mut said: Option<String> = None;
                let mut failed = false;
                while !stopped.load(Ordering::Acquire) && !send.is_closed() {
                    match listen(&send, &ready, &epoch, &stopped) {
                        Ok(()) => {
                            if failed {
                                log::info!("stream sound: the Mac's sound is passed on again");
                            }
                            said = None;
                            failed = false;
                        }
                        Err(error) => {
                            failed = true;
                            if said.as_deref() != Some(error.as_str()) {
                                log::warn!("stream sound: {error}");
                                said = Some(error);
                            }
                            std::thread::park_timeout(AGAIN);
                        }
                    }
                }
                if send.is_closed() {
                    stopped.store(true, Ordering::Release);
                }
            })
            .ok()?;
        Some(Self { stop, thread: Some(thread) })
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            // (Waited for: the Mac's output is back once the share has ended.)
            thread.thread().unpark();
            let _ = thread.join();
        }
    }
}

/// Passes the Mac's sound on until told to stop, or (`Ok` too) until its output changed.
fn listen(send: &Sender<AudioChunk>, ready: &Arc<AtomicBool>, epoch: &Arc<AtomicU64>, stop: &AtomicBool) -> Result<(), String> {
    let mut tap = Tap::start(|rate| {
        log::info!("stream sound: listening at {rate} Hz");
        let mut feed = Feed::new(rate);
        let (to, ready, epoch) = (send.clone(), ready.clone(), epoch.clone());
        move |samples: &[f32]| {
            let secure = ready.load(Ordering::Acquire);
            feed.push(samples, |samples| {
                if secure {
                    // (Full: the transport is behind, and this would only be late.)
                    let _ = to.try_send(AudioChunk { samples, epoch: epoch.load(Ordering::Acquire) });
                }
            });
        }
    })?;
    let start = std::time::Instant::now();
    while !stop.load(Ordering::Acquire) && !send.is_closed() {
        std::thread::park_timeout(LOOK);
        if !stop.load(Ordering::Acquire) && !tap.look() {
            // (One that never lasts is a failure, or the speakers would stutter for good.)
            if start.elapsed() < 2 * LOOK {
                return Err("the sound stood still".into());
            }
            log::info!("stream sound: the Mac's output changed");
            break;
        }
    }
    if send.is_closed() {
        stop.store(true, Ordering::Release);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_sides_come_through_at_48_khz() {
        for rate in [48_000u32, 44_100, 96_000] {
            let mut feed = Feed::new(rate);
            let second: Vec<f32> = (0..rate).flat_map(|_| [0.5, -0.25]).collect();
            let mut out = Vec::new();
            for part in second.chunks(1024) {
                feed.push(part, |chunk| {
                    assert_eq!(chunk.len(), CHUNK);
                    out.extend(chunk);
                });
            }
            assert!((out.len() as i64 / 2 - 48_000).abs() < 1000, "{rate}: {}", out.len());
            let late = &out[out.len() - 200..];
            assert!(late.chunks_exact(2).all(|f| (f[0] - 0.5).abs() < 0.01 && (f[1] + 0.25).abs() < 0.01), "{rate}: {late:?}");
        }
    }
}
