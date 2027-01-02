//! Saving a video as another kind of file, from its player's "Save As" menu.
//! macOS's own converter makes MP4, MOV and M4A; a GIF, a WAV and a still are
//! made here on every system. The video is downloaded to a temporary file and
//! read from there piece by piece, never held whole in memory, and what is
//! made moves to the place you picked only once it is complete.

use crate::media_copy::{download, tell};
use eframe::egui;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    /// The file as it was sent.
    Original,
    #[cfg(target_os = "macos")]
    Mp4,
    #[cfg(target_os = "macos")]
    SmallMp4,
    #[cfg(target_os = "macos")]
    Mov,
    Gif,
    #[cfg(target_os = "macos")]
    M4a,
    Wav,
}

impl Format {
    pub const ALL: &'static [Format] = &[
        Format::Original,
        #[cfg(target_os = "macos")]
        Format::Mp4,
        #[cfg(target_os = "macos")]
        Format::SmallMp4,
        #[cfg(target_os = "macos")]
        Format::Mov,
        Format::Gif,
        #[cfg(target_os = "macos")]
        Format::M4a,
        Format::Wav,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Format::Original => "Original File",
            #[cfg(target_os = "macos")]
            Format::Mp4 => "MP4",
            #[cfg(target_os = "macos")]
            Format::SmallMp4 => "MP4, Smaller (540p)",
            #[cfg(target_os = "macos")]
            Format::Mov => "MOV",
            Format::Gif => "GIF (First Minute)",
            #[cfg(target_os = "macos")]
            Format::M4a => "Sound Only (M4A)",
            Format::Wav => "Sound Only (WAV)",
        }
    }

    fn extension(self, url: &str) -> &'static str {
        match self {
            Format::Original => crate::video_player::video_extension(url),
            #[cfg(target_os = "macos")]
            Format::Mp4 | Format::SmallMp4 => "mp4",
            #[cfg(target_os = "macos")]
            Format::Mov => "mov",
            Format::Gif => "gif",
            #[cfg(target_os = "macos")]
            Format::M4a => "m4a",
            Format::Wav => "wav",
        }
    }
}

/// A GIF's widest side, pictures a second and length: what sites take, and
/// small enough to send.
const GIF_SIDE: usize = 480;
const GIF_FPS: i64 = 15;
const GIF_SECONDS: i64 = 60;

/// A save is running (one at a time), and how far it is in thousandths.
static BUSY: AtomicBool = AtomicBool::new(false);
static DONE: AtomicU32 = AtomicU32::new(0);

/// How far the save that is running has got (0 to 1).
pub fn progress() -> Option<f32> {
    BUSY.load(Ordering::Relaxed).then(|| DONE.load(Ordering::Relaxed) as f32 / 1000.0)
}

fn at(ctx: &egui::Context, share: f32) {
    let new = (share.clamp(0.0, 1.0) * 1000.0) as u32;
    if DONE.swap(new, Ordering::Relaxed) / 10 != new / 10 {
        ctx.request_repaint();
    }
}

/// The link's file name without its extension.
fn stem(url: &str) -> &str {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    let name = path.rsplit('/').next().filter(|n| !n.is_empty()).unwrap_or("video");
    name.rsplit_once('.').map_or(name, |(stem, _)| stem)
}

/// A file that goes when this does.
struct Temp(PathBuf);

impl Temp {
    fn new(extension: &str) -> Self {
        Self(std::env::temp_dir().join(format!("rustcord-save-{:016x}.{extension}", rand::random::<u64>())))
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Asks where, then saves the video at `url` there as `format`, on a thread
/// of its own.
pub fn save(ctx: &egui::Context, url: &str, format: Format) {
    if format == Format::Original {
        crate::media_copy::save_video(ctx, url);
        return;
    }
    if BUSY.swap(true, Ordering::Relaxed) {
        tell(ctx, crate::i18n::tr("Another video is still being saved.").to_string(), true);
        return;
    }
    DONE.store(0, Ordering::Relaxed);
    let (url, thread_ctx) = (url.split('#').next().unwrap_or(url).to_string(), ctx.clone());
    let started = std::thread::Builder::new().name("rustcord-export".into()).spawn(move || {
        let ctx = thread_ctx;
        /// Free again even if a decoder panics.
        struct Free;
        impl Drop for Free {
            fn drop(&mut self) {
                BUSY.store(false, Ordering::Relaxed);
            }
        }
        let _free = Free;
        let name = format!("{}.{}", stem(&url), format.extension(&url));
        let Some(target) = rfd::FileDialog::new().set_title(crate::i18n::tr("Save Video")).set_file_name(name).save_file() else { return };
        ctx.request_repaint();
        match make(&ctx, &url, format, &target) {
            Ok(()) => tell(&ctx, crate::i18n::tr("Video Saved").to_string(), false),
            Err(e) => {
                log::warn!("video export: {format:?}: {e}");
                tell(&ctx, crate::i18n::trf("Couldn't save the video: {e}", &[("e", &e)]), true);
            }
        }
    });
    if started.is_err() {
        BUSY.store(false, Ordering::Relaxed);
    }
}

fn make(ctx: &egui::Context, url: &str, format: Format, target: &Path) -> Result<(), String> {
    let source = Temp::new(crate::video_player::video_extension(url));
    // (The download is about half of it.)
    download(url, &source.0, &mut |share| at(ctx, share * 0.5))?;
    let made = Temp::new(format.extension(url));
    let mut step = |share: f32| at(ctx, 0.5 + share * 0.5);
    match format {
        Format::Original => return Err("nothing to convert".into()),
        Format::Gif => gif(&source.0, &made.0, &mut step)?,
        Format::Wav => wav(&source.0, &made.0)?,
        #[cfg(target_os = "macos")]
        Format::Mp4 | Format::SmallMp4 | Format::Mov | Format::M4a => {
            use macvideo::export::Kind;
            let kind = match format {
                Format::SmallMp4 => Kind::SmallMp4,
                Format::Mov => Kind::Mov,
                Format::M4a => Kind::M4a,
                _ => Kind::Mp4,
            };
            macvideo::export::export(&source.0, &made.0, kind, |share| {
                step(share);
                true
            })?;
        }
    }
    // (A rename doesn't reach another disk.)
    if std::fs::rename(&made.0, target).is_err() {
        std::fs::copy(&made.0, target).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Every picture of the file at `from`: `scale` sees each (in the decoder's
/// memory), `on_frame` gets what it made and stops it by returning false.
fn pictures<T>(from: &Path, scale: &dyn Fn(&crate::video::FrameRows) -> T, on_frame: &mut dyn FnMut(i64, T) -> bool) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    return crate::video::mac_file_frames(from, scale, on_frame);
    #[cfg(any(windows, target_os = "linux"))]
    return crate::video::mp4_frames_ctl(crate::video::MediaSrc::Url(from.to_str().ok_or("the file's name")?), scale, &mut || None, &mut |_| {}, on_frame);
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        let _ = (from, scale, on_frame);
        Err("this system can't read videos".into())
    }
}

/// The GIF's picture that the video's at `at` (100 ns) falls on. (Times are
/// rounded down: a hair before a picture's own is still that picture's.)
fn slot(at: i64) -> i64 {
    (at + 1_000) * GIF_FPS / 10_000_000
}

fn gif(from: &Path, to: &Path, step: &mut dyn FnMut(f32)) -> Result<(), String> {
    use image::codecs::gif::{GifEncoder, Repeat};
    let file = std::io::BufWriter::new(std::fs::File::create(to).map_err(|e| e.to_string())?);
    let mut encoder = GifEncoder::new_with_speed(file, 10);
    encoder.set_repeat(Repeat::Infinite).map_err(|e| e.to_string())?;
    let next = std::cell::Cell::new(0i64);
    // Only pictures that go in are converted and shrunk. (Counted here: a few
    // are read ahead of the ones handed over below.)
    let scale = |frame: &crate::video::FrameRows| {
        let slot = slot(frame.at);
        // (Sparse pictures, a screen that stood still, leave none behind to make up.)
        (slot >= next.get()).then(|| {
            next.set(slot + 1);
            crate::video::fit_video(frame, GIF_SIDE, GIF_SIDE)
        })
    };
    let mut failed = None;
    pictures(from, &scale, &mut |at, picture| {
        if at > GIF_SECONDS * 10_000_000 {
            return false;
        }
        let Some(picture) = picture else { return true };
        let written = rgba(&picture).and_then(|pixels| {
            let [w, h] = picture.size.map(|n| n as u32);
            let pixels = image::RgbaImage::from_raw(w, h, pixels).ok_or("a broken picture")?;
            let delay = image::Delay::from_numer_denom_ms(1000, GIF_FPS as u32);
            encoder.encode_frame(image::Frame::from_parts(pixels, 0, 0, delay)).map_err(|e| e.to_string())
        });
        step(at as f32 / (GIF_SECONDS * 10_000_000) as f32);
        failed = written.err();
        failed.is_none()
    })?;
    match failed {
        Some(e) => Err(e),
        None if next.get() == 0 => Err("no pictures in the video".into()),
        None => Ok(()),
    }
}

/// A WAV file's header for `bytes` of 16-bit sound.
fn wav_header(channels: u16, rate: u32, bytes: u32) -> Vec<u8> {
    let frame = channels * 2;
    let mut h = Vec::with_capacity(44);
    h.extend(b"RIFF");
    h.extend((36 + bytes).to_le_bytes());
    h.extend(b"WAVEfmt ");
    h.extend(16u32.to_le_bytes());
    h.extend(1u16.to_le_bytes());
    h.extend(channels.to_le_bytes());
    h.extend(rate.to_le_bytes());
    h.extend((rate * u32::from(frame)).to_le_bytes());
    h.extend(frame.to_le_bytes());
    h.extend(16u16.to_le_bytes());
    h.extend(b"data");
    h.extend(bytes.to_le_bytes());
    h
}

fn wav(from: &Path, to: &Path) -> Result<(), String> {
    use std::io::{Seek, SeekFrom, Write};
    const SILENT: &str = "the video has no sound";
    let mut file = std::io::BufWriter::new(std::fs::File::create(to).map_err(|e| e.to_string())?);
    file.write_all(&[0; 44]).map_err(|e| e.to_string())?;
    let (mut bytes, mut failed) = (0u32, None);
    let mut write = |piece: &[u8]| {
        // (A WAV file counts its bytes in 32 bits.)
        let Some(total) = bytes.checked_add(piece.len() as u32).filter(|n| *n < u32::MAX - 36) else { return false };
        bytes = total;
        failed = file.write_all(piece).err();
        failed.is_none()
    };
    #[cfg(target_os = "macos")]
    let format = {
        macvideo::export::sound(from, &mut write)?;
        let (rate, channels) = macvideo::export::SOUND;
        (channels, rate)
    };
    #[cfg(any(windows, target_os = "linux"))]
    let format = {
        let mut format = None;
        let source = crate::video::MediaSrc::Url(from.to_str().ok_or("the file's name")?);
        // (An empty piece says it is at the end.)
        let mut each = |_: i64, sound: Vec<f32>| {
            let piece: Vec<u8> = sound.iter().flat_map(|s| ((s.clamp(-1.0, 1.0) * 32767.0) as i16).to_le_bytes()).collect();
            !sound.is_empty() && write(&piece)
        };
        crate::video::mp4_audio_stream(source, &mut || None, &mut |channels, rate| format = Some((channels, rate)), &mut each)?;
        format.ok_or(SILENT)?
    };
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    let format = {
        let _ = (from, &mut write);
        (2, 48_000)
    };
    if let Some(e) = failed {
        return Err(e.to_string());
    }
    if bytes == 0 {
        return Err(SILENT.into());
    }
    file.seek(SeekFrom::Start(0)).and_then(|_| file.write_all(&wav_header(format.0, format.1, bytes))).and_then(|_| file.flush()).map_err(|e| e.to_string())
}

/// A video picture's pixels.
fn rgba(picture: &egui::epaint::VideoImage) -> Result<Vec<u8>, String> {
    match &picture.pixels {
        egui::epaint::VideoPixels::Rgba(pixels) => Ok(pixels.to_vec()),
        #[cfg(target_os = "macos")]
        egui::epaint::VideoPixels::Surface(surface) => surface.rgba().map_err(Into::into),
    }
}

/// Saves the picture a video stands at as a PNG, wherever you pick.
pub fn save_still(ctx: &egui::Context, url: &str, secs: f64, picture: egui::epaint::VideoImage) {
    let time = crate::video_player::fmt_time(secs).replace(':', "-");
    let (name, ctx) = (format!("{} {time}.png", stem(url)), ctx.clone());
    let _ = std::thread::Builder::new().name("rustcord-still".into()).spawn(move || {
        let Some(path) = rfd::FileDialog::new().set_title(crate::i18n::tr("Save Image")).set_file_name(name).save_file() else { return };
        let saved = rgba(&picture).and_then(|pixels| {
            let [w, h] = picture.size.map(|n| n as u32);
            image::save_buffer_with_format(&path, &pixels, w, h, image::ExtendedColorType::Rgba8, image::ImageFormat::Png).map_err(|e| e.to_string())
        });
        match saved {
            Ok(()) => tell(&ctx, crate::i18n::tr("Image Saved").to_string(), false),
            Err(e) => {
                log::warn!("video still: {e}");
                tell(&ctx, crate::i18n::tr("Unable to save image").to_string(), true);
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_are_named_after_the_video() {
        assert_eq!(stem("https://cdn.discordapp.com/attachments/1/2/my.clip.mp4?ex=1"), "my.clip");
        assert_eq!(stem("https://example.com/"), "video");
        assert_eq!(Format::Gif.extension("https://example.com/a.mp4"), "gif");
        assert_eq!(Format::Original.extension("https://example.com/a.webm"), "webm");
    }

    #[test]
    fn a_gif_keeps_fifteen_pictures_a_second() {
        let kept = |fps: i64| {
            let mut slots: Vec<i64> = (0..fps * 2).map(|i| slot(i * 10_000_000 / fps)).collect();
            slots.dedup();
            slots.len()
        };
        assert_eq!((kept(60), kept(30)), (30, 30));
    }

    /// The clip of the repository's own video tests, as a GIF and as sound.
    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn a_clip_becomes_a_gif() {
        use image::AnimationDecoder;
        let clip = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../../crates/macvideo/tests/clip.mp4"));
        let out = Temp::new("gif");
        gif(clip, &out.0, &mut |_| {}).unwrap();
        let decoder = image::codecs::gif::GifDecoder::new(std::io::BufReader::new(std::fs::File::open(&out.0).unwrap())).unwrap();
        let frames = decoder.into_frames().collect_frames().unwrap();
        // Two seconds, red on the left and blue on the right.
        assert!((29..=31).contains(&frames.len()), "{}", frames.len());
        let picture = frames[10].buffer();
        assert_eq!(picture.dimensions(), (320, 180));
        let (left, right) = (picture.get_pixel(20, 90).0, picture.get_pixel(300, 90).0);
        assert!(left[0] > 170 && left[2] < 80 && right[2] > 170 && right[0] < 80, "{left:?} {right:?}");
        let sound = Temp::new("wav");
        wav(clip, &sound.0).unwrap();
        let bytes = std::fs::read(&sound.0).unwrap();
        // (Channels, rate and size as its own header has them: two seconds.)
        let number = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
        assert_eq!(number(40) as usize, bytes.len() - 44);
        let secs = f64::from(number(40)) / f64::from(number(28));
        assert!((1.9..2.2).contains(&secs), "{secs}");
    }

    #[test]
    fn wav_headers_say_what_follows() {
        let h = wav_header(2, 48_000, 400);
        assert_eq!(h.len(), 44);
        assert_eq!(h[4..8], 436u32.to_le_bytes());
        assert_eq!(h[28..32], 192_000u32.to_le_bytes());
        assert_eq!(h[40..44], 400u32.to_le_bytes());
    }
}
