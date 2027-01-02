//! Writes a video file again in another format, and a file's sound as samples.
use crate::cf::{self, Owned, Ref};
use crate::player::url;
use block2::RcBlock;
use objc2::rc::{autoreleasepool, Allocated, Retained};
use objc2::runtime::{AnyObject, Bool};
use objc2::{class, msg_send};
use objc2_foundation::NSString;
use std::path::Path;
use std::time::Duration;

#[link(name = "AVFoundation", kind = "framework")]
extern "C" {
    static AVMediaTypeAudio: Ref;
    static AVFileTypeMPEG4: Ref;
    static AVFileTypeQuickTimeMovie: Ref;
    static AVFileTypeAppleM4A: Ref;
    static AVAssetExportPresetPassthrough: Ref;
    static AVAssetExportPresetHighestQuality: Ref;
    static AVAssetExportPreset960x540: Ref;
    static AVAssetExportPresetAppleM4A: Ref;
    static AVFormatIDKey: Ref;
    static AVSampleRateKey: Ref;
    static AVNumberOfChannelsKey: Ref;
    static AVLinearPCMBitDepthKey: Ref;
    static AVLinearPCMIsFloatKey: Ref;
    static AVLinearPCMIsBigEndianKey: Ref;
    static AVLinearPCMIsNonInterleaved: Ref;
}

#[link(name = "CoreMedia", kind = "framework")]
extern "C" {
    fn CMSampleBufferGetDataBuffer(sample: Ref) -> Ref;
    fn CMBlockBufferGetDataLength(block: Ref) -> usize;
    fn CMBlockBufferCopyDataBytes(block: Ref, offset: usize, length: usize, to: *mut std::ffi::c_void) -> i32;
}

/// What a video can be written as.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// The same pictures and sound where the format can hold them as they
    /// are; otherwise encoded again at the best quality.
    Mp4,
    Mov,
    /// MP4, 960 x 540 at most.
    SmallMp4,
    /// The sound alone.
    M4a,
}

const FAILED: &str = "macOS couldn't write the video";
/// Samples a second and channels of [`sound`].
pub const SOUND: (u32, u16) = (48_000, 2);

fn asset(from: &Path) -> Result<Retained<AnyObject>, String> {
    let url = from.to_str().and_then(url).ok_or(FAILED)?;
    // SAFETY: AVURLAsset's constructor, with a file's address and no options.
    let asset: Option<Retained<AnyObject>> = unsafe { msg_send![class!(AVURLAsset), URLAssetWithURL: &*url, options: None::<&AnyObject>] };
    asset.ok_or_else(|| FAILED.into())
}

/// Writes the video file `from` to `to` (which must not exist yet) as `kind`.
/// `step` hears how far it is (0 to 1) and stops it by returning false.
pub fn export(from: &Path, to: &Path, kind: Kind, mut step: impl FnMut(f32) -> bool) -> Result<(), String> {
    // SAFETY: immutable constants of the framework.
    let (presets, file_type) = unsafe {
        match kind {
            Kind::Mp4 => (&[AVAssetExportPresetPassthrough, AVAssetExportPresetHighestQuality][..], AVFileTypeMPEG4),
            Kind::Mov => (&[AVAssetExportPresetPassthrough, AVAssetExportPresetHighestQuality][..], AVFileTypeQuickTimeMovie),
            Kind::SmallMp4 => (&[AVAssetExportPreset960x540][..], AVFileTypeMPEG4),
            Kind::M4a => (&[AVAssetExportPresetAppleM4A][..], AVFileTypeAppleM4A),
        }
    };
    let mut failed = FAILED.to_string();
    for &preset in presets {
        let result = autoreleasepool(|_| {
            let asset = asset(from)?;
            let target = to.to_str().and_then(url).ok_or(FAILED)?;
            // SAFETY: the session's constructor and properties, each given objects of the
            // types it takes (Core Foundation's strings are Foundation's); the handler
            // takes nothing and is copied by the session.
            unsafe {
                let session: Allocated<AnyObject> = msg_send![class!(AVAssetExportSession), alloc];
                let session: Option<Retained<AnyObject>> = msg_send![session, initWithAsset: &*asset, presetName: preset.cast::<AnyObject>()];
                let session = session.ok_or(FAILED)?;
                let types: Retained<AnyObject> = msg_send![&*session, supportedFileTypes];
                let can: Bool = msg_send![&*types, containsObject: file_type.cast::<AnyObject>()];
                if !can.as_bool() {
                    return Err(FAILED.to_string());
                }
                let _: () = msg_send![&*session, setOutputFileType: file_type.cast::<AnyObject>()];
                let _: () = msg_send![&*session, setOutputURL: &*target];
                let _: () = msg_send![&*session, setShouldOptimizeForNetworkUse: Bool::YES];
                let nothing = RcBlock::new(|| {});
                let _: () = msg_send![&*session, exportAsynchronouslyWithCompletionHandler: &*nothing];
                loop {
                    // (0 unknown, 1 waiting, 2 exporting, 3 completed, 4 failed, 5 cancelled.)
                    let status: isize = msg_send![&*session, status];
                    match status {
                        3 => return Ok(()),
                        4 | 5 => {
                            let error: Option<Retained<AnyObject>> = msg_send![&*session, error];
                            let words: Option<Retained<NSString>> = error.and_then(|error| msg_send![&*error, localizedDescription]);
                            return Err(words.map_or_else(|| FAILED.into(), |words| words.to_string()));
                        }
                        _ => {}
                    }
                    let progress: f32 = msg_send![&*session, progress];
                    if !step(progress) {
                        let _: () = msg_send![&*session, cancelExport];
                        return Err("stopped".into());
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        });
        match result {
            Ok(()) => return Ok(()),
            Err(e) => {
                let _ = std::fs::remove_file(to);
                failed = e;
            }
        }
    }
    Err(failed)
}

/// Hands the sound of the file `from` to `each`, piece by piece, as
/// interleaved 16-bit little-endian samples ([`SOUND`]), until that returns
/// false. False if it has none.
pub fn sound(from: &Path, mut each: impl FnMut(&[u8]) -> bool) -> Result<bool, String> {
    autoreleasepool(|_| {
        let asset = asset(from)?;
        // SAFETY: as in `clip::pictures`, for the file's first sound track; each sample is
        // owned until its bytes (within the length it says) have been copied.
        unsafe {
            let tracks: Retained<AnyObject> = msg_send![&*asset, tracksWithMediaType: AVMediaTypeAudio.cast::<AnyObject>()];
            let track: Option<Retained<AnyObject>> = msg_send![&*tracks, firstObject];
            let Some(track) = track else { return Ok(false) };
            let format = cf::int(i32::from_be_bytes(*b"lpcm"));
            let (rate, channels, bits) = (cf::float(f64::from(SOUND.0)), cf::int(i32::from(SOUND.1)), cf::int(16));
            let settings = cf::dictionary(&[
                (AVFormatIDKey, format.0),
                (AVSampleRateKey, rate.0),
                (AVNumberOfChannelsKey, channels.0),
                (AVLinearPCMBitDepthKey, bits.0),
                (AVLinearPCMIsFloatKey, cf::boolean(false)),
                (AVLinearPCMIsBigEndianKey, cf::boolean(false)),
                (AVLinearPCMIsNonInterleaved, cf::boolean(false)),
            ]);
            let output: Option<Retained<AnyObject>> =
                msg_send![class!(AVAssetReaderTrackOutput), assetReaderTrackOutputWithTrack: &*track, outputSettings: settings.0.cast::<AnyObject>()];
            let output = output.ok_or(FAILED)?;
            let reader: Option<Retained<AnyObject>> = msg_send![class!(AVAssetReader), assetReaderWithAsset: &*asset, error: std::ptr::null_mut::<*mut AnyObject>()];
            let reader = reader.ok_or(FAILED)?;
            let can: Bool = msg_send![&*reader, canAddOutput: &*output];
            if !can.as_bool() {
                return Err(FAILED.into());
            }
            let _: () = msg_send![&*reader, addOutput: &*output];
            let started: Bool = msg_send![&*reader, startReading];
            if !started.as_bool() {
                return Err(FAILED.into());
            }
            let mut bytes = Vec::new();
            loop {
                let more = autoreleasepool(|_| {
                    let sample: *mut crate::clip::SampleBuffer = msg_send![&*output, copyNextSampleBuffer];
                    if sample.is_null() {
                        return false;
                    }
                    let sample = Owned(sample as Ref);
                    let block = CMSampleBufferGetDataBuffer(sample.0);
                    if block.is_null() {
                        return true;
                    }
                    bytes.resize(CMBlockBufferGetDataLength(block), 0);
                    if CMBlockBufferCopyDataBytes(block, 0, bytes.len(), bytes.as_mut_ptr().cast()) != 0 {
                        return false;
                    }
                    each(&bytes)
                });
                if !more {
                    break;
                }
            }
            let _: () = msg_send![&*reader, cancelReading];
            Ok(true)
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_a_clip_in_other_formats() {
        let clip = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/clip.mp4"));
        for (kind, name) in [(Kind::Mp4, "a.mp4"), (Kind::Mov, "a.mov"), (Kind::SmallMp4, "b.mp4")] {
            let out = std::env::temp_dir().join(format!("macvideo-{}-{name}", std::process::id()));
            let _ = std::fs::remove_file(&out);
            export(clip, &out, kind, |_| true).unwrap_or_else(|e| panic!("{kind:?}: {e}"));
            let mut pictures = 0;
            crate::clip::pictures(&out, |_, _| {
                pictures += 1;
                true
            })
            .unwrap();
            let _ = std::fs::remove_file(&out);
            assert!((58..=62).contains(&pictures), "{kind:?}: {pictures}");
        }
        assert!(export(Path::new("/nonexistent.mp4"), Path::new("/tmp/macvideo-none.mp4"), Kind::Mp4, |_| true).is_err());
    }

    #[test]
    fn reads_a_files_sound() {
        // Half a second of silence, 8 kHz mono, as a WAV file.
        let data = 8_000u32;
        let mut wav = Vec::new();
        wav.extend(b"RIFF");
        wav.extend((36 + data).to_le_bytes());
        wav.extend(b"WAVEfmt ");
        wav.extend(16u32.to_le_bytes());
        wav.extend([1u16, 1].iter().flat_map(|n| n.to_le_bytes()));
        wav.extend([8_000u32, 16_000].iter().flat_map(|n| n.to_le_bytes()));
        wav.extend([2u16, 16].iter().flat_map(|n| n.to_le_bytes()));
        wav.extend(b"data");
        wav.extend(data.to_le_bytes());
        wav.resize(44 + data as usize, 0);
        let path = std::env::temp_dir().join(format!("macvideo-{}.wav", std::process::id()));
        std::fs::write(&path, wav).unwrap();
        let mut bytes = 0;
        let any = sound(&path, |piece| {
            bytes += piece.len();
            true
        });
        let _ = std::fs::remove_file(&path);
        assert_eq!(any, Ok(true));
        // 48 000 a second in stereo, two bytes each (the resampler may add or hold back a little).
        assert!((90_000..102_000).contains(&bytes), "{bytes}");
    }
}
