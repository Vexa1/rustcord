// RustCord's own (MIT OR Apache-2.0, like the rest of this crate). See crates/voice/NOTICE.md.
//! What the Mac plays, for the shared screen, from the virtual cable `macvideo::sound` leads
//! it into. RustCord's own sound never goes there.
use super::{AudioChunk, MAX_AUDIO_SAMPLES};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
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

/// The cable's sound as 48 kHz stereo chunks.
struct Feed {
    channels: usize,
    /// One per side, where the cable runs at another rate.
    resamplers: Option<[crate::mic::Resampler; 2]>,
    pending: Vec<f32>,
}

impl Feed {
    fn new(rate: u32, channels: u16) -> Self {
        let resamplers = crate::mic::Resampler::new(rate).zip(crate::mic::Resampler::new(rate));
        Self { channels: usize::from(channels.max(1)), resamplers: resamplers.map(|(left, right)| [left, right]), pending: Vec::with_capacity(MAX_AUDIO_SAMPLES) }
    }

    fn push(&mut self, samples: &[f32], mut chunk: impl FnMut(Vec<f32>)) {
        for frame in samples.chunks_exact(self.channels) {
            let (left, right) = (frame[0], *frame.get(1).unwrap_or(&frame[0]));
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
                let mut failures = 0;
                while !stopped.load(Ordering::Acquire) {
                    match listen(&send, &ready, &epoch, &stopped) {
                        Ok(()) => failures = 0,
                        Err(error) => {
                            log::warn!("stream sound: {error}");
                            failures += 1;
                            if failures == 3 {
                                return;
                            }
                        }
                    }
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
    let tap = Tap::start()?;
    let host = cpal::default_host();
    let device = host
        .input_devices()
        .map_err(|e| e.to_string())?
        .find(|device| device.id().is_ok_and(|id| id.id() == tap.cable()))
        .ok_or("the virtual cable is gone")?;
    let config = device.default_input_config().map_err(|e| e.to_string())?;
    log::info!("stream sound: listening to {} ({} Hz)", crate::audio::label(&device), config.sample_rate());
    let mut feed = Feed::new(config.sample_rate(), config.channels());
    let (to, ready, epoch) = (send.clone(), ready.clone(), epoch.clone());
    let failed = Arc::new(AtomicBool::new(false));
    let failure = failed.clone();
    let stream = device
        .build_input_stream(
            config.config(),
            move |samples: &[f32], _| {
                let secure = ready.load(Ordering::Acquire);
                feed.push(samples, |samples| {
                    if secure {
                        // (Full: the transport is behind, and this would only be late.)
                        let _ = to.try_send(AudioChunk { samples, epoch: epoch.load(Ordering::Acquire) });
                    }
                });
            },
            move |error| {
                if crate::audio::is_fatal_error(&error) {
                    failure.store(true, Ordering::Release);
                }
            },
            None,
        )
        .map_err(|e| e.to_string())?;
    stream.play().map_err(|e| e.to_string())?;
    while !stop.load(Ordering::Acquire) && !send.is_closed() {
        std::thread::park_timeout(LOOK);
        if failed.load(Ordering::Acquire) || !tap.in_use() {
            log::info!("stream sound: the Mac's output changed");
            std::thread::sleep(Duration::from_millis(100));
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
            let mut feed = Feed::new(rate, 2);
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
