//! Reads every picture of a short video file (GIFs sent as MP4), as fast as
//! it decodes.
use crate::cf::{self, Owned, Ref};
use crate::pixel::BGRA;
use crate::player::url;
use crate::PixelBuffer;
use objc2::encode::{Encoding, RefEncode};
use objc2::rc::{autoreleasepool, Retained};
use objc2::runtime::{AnyObject, Bool};
use objc2::{class, msg_send};
use objc2_core_media::CMTime;
use std::path::Path;

#[link(name = "CoreMedia", kind = "framework")]
extern "C" {
    fn CMSampleBufferGetImageBuffer(sample: Ref) -> Ref;
    fn CMSampleBufferGetPresentationTimeStamp(sample: Ref) -> CMTime;
}

#[link(name = "CoreVideo", kind = "framework")]
extern "C" {
    static kCVPixelBufferPixelFormatTypeKey: Ref;
}

#[link(name = "AVFoundation", kind = "framework")]
extern "C" {
    static AVMediaTypeVideo: Ref;
}

/// What a `CMSampleBufferRef` points to, for Objective-C's type checks.
#[repr(C)]
pub(crate) struct SampleBuffer {
    _opaque: [u8; 0],
}

// SAFETY: how Core Media's header has it.
unsafe impl RefEncode for SampleBuffer {
    const ENCODING_REF: Encoding = Encoding::Pointer(&Encoding::Struct("opaqueCMSampleBuffer", &[]));
}

const FAILED: &str = "macOS couldn't read the video";

/// Hands every picture of the file at `path` (BGRA) to `each` with its time in
/// 100 ns, in showing order, until that returns false. True if there was any.
pub fn pictures(path: &Path, mut each: impl FnMut(&PixelBuffer, i64) -> bool) -> Result<bool, &'static str> {
    let source = path.to_str().ok_or(FAILED)?;
    autoreleasepool(|_| {
        // SAFETY: AVFoundation's constructors and properties, each given objects of the
        // types it takes; Core Foundation's strings, numbers and dictionaries are
        // Foundation's. Every sample is owned until its picture has been looked at.
        unsafe {
            let url = url(source).ok_or(FAILED)?;
            let asset: Option<Retained<AnyObject>> = msg_send![class!(AVURLAsset), URLAssetWithURL: &*url, options: None::<&AnyObject>];
            let asset = asset.ok_or(FAILED)?;
            let tracks: Retained<AnyObject> = msg_send![&*asset, tracksWithMediaType: AVMediaTypeVideo.cast::<AnyObject>()];
            let track: Option<Retained<AnyObject>> = msg_send![&*tracks, firstObject];
            let track = track.ok_or(FAILED)?;
            let format = cf::int(BGRA as i32);
            let settings = cf::dictionary(&[(kCVPixelBufferPixelFormatTypeKey, format.0)]);
            let output: Option<Retained<AnyObject>> =
                msg_send![class!(AVAssetReaderTrackOutput), assetReaderTrackOutputWithTrack: &*track, outputSettings: settings.0.cast::<AnyObject>()];
            let output = output.ok_or(FAILED)?;
            let _: () = msg_send![&*output, setAlwaysCopiesSampleData: Bool::NO];
            let reader: Option<Retained<AnyObject>> = msg_send![class!(AVAssetReader), assetReaderWithAsset: &*asset, error: std::ptr::null_mut::<*mut AnyObject>()];
            let reader = reader.ok_or(FAILED)?;
            let can: Bool = msg_send![&*reader, canAddOutput: &*output];
            if !can.as_bool() {
                return Err(FAILED);
            }
            let _: () = msg_send![&*reader, addOutput: &*output];
            let started: Bool = msg_send![&*reader, startReading];
            if !started.as_bool() {
                return Err(FAILED);
            }
            let mut any = false;
            loop {
                let more = autoreleasepool(|_| {
                    let sample: *mut SampleBuffer = msg_send![&*output, copyNextSampleBuffer];
                    if sample.is_null() {
                        return false;
                    }
                    let sample = Owned(sample as Ref);
                    let image = CMSampleBufferGetImageBuffer(sample.0);
                    if image.is_null() {
                        return true;
                    }
                    let time = CMSampleBufferGetPresentationTimeStamp(sample.0);
                    let (value, scale) = (time.value, i64::from(time.timescale).max(1));
                    any = true;
                    each(&PixelBuffer::retained(image), (i128::from(value) * 10_000_000 / i128::from(scale)) as i64)
                });
                if !more {
                    break;
                }
            }
            let _: () = msg_send![&*reader, cancelReading];
            Ok(any)
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_every_picture_of_a_clip_in_order() {
        let path = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/clip.mp4"));
        let mut times = Vec::new();
        let any = pictures(path, |picture, at| {
            assert_eq!((picture.width(), picture.height()), (320, 180));
            // The clip is red on the left and blue on the right.
            picture
                .read(|planes| {
                    let at = |x: usize| <[u8; 4]>::try_from(&planes.first[90 * planes.first_stride + x * 4..][..4]).unwrap();
                    let (left, right) = (at(20), at(300));
                    assert!(left[2] > 180 && left[0] < 70, "{left:?}");
                    assert!(right[0] > 180 && right[2] < 70, "{right:?}");
                })
                .unwrap();
            times.push(at);
            true
        });
        assert_eq!(any, Ok(true));
        assert_eq!(times.len(), 60);
        assert!(times.windows(2).all(|t| t[0] < t[1]), "{times:?}");
        let mut seen = 0;
        pictures(path, |_, _| {
            seen += 1;
            false
        })
        .unwrap();
        assert_eq!(seen, 1);
        assert!(pictures(Path::new("/nonexistent.mp4"), |_, _| true).is_err());
    }
}
