//! H.264 decoding on the video hardware with VideoToolbox: one access unit goes
//! in and one picture comes out, synchronously. Any failure makes the caller
//! fall back to its software decoder.
use crate::cf::{self, CFBooleanGetValue, Owned, Ref};
use crate::PixelBuffer;
use objc2_core_media::CMTime;
use std::ffi::c_void;
use std::ptr::{null, null_mut};

type Status = i32;

#[repr(C)]
struct OutputCallback {
    call: extern "C" fn(*mut c_void, *mut c_void, Status, u32, Ref, CMTime, CMTime),
    context: *mut c_void,
}

#[link(name = "CoreMedia", kind = "framework")]
extern "C" {
    fn CMVideoFormatDescriptionCreateFromH264ParameterSets(allocator: Ref, count: usize, sets: *const *const u8, sizes: *const usize, length_size: i32, out: *mut Ref) -> Status;
    fn CMBlockBufferCreateWithMemoryBlock(allocator: Ref, block: *mut c_void, length: usize, block_allocator: Ref, source: Ref, offset: usize, data_length: usize, flags: u32, out: *mut Ref) -> Status;
    fn CMBlockBufferReplaceDataBytes(source: *const c_void, destination: Ref, offset: usize, length: usize) -> Status;
    fn CMSampleBufferCreateReady(allocator: Ref, data: Ref, format: Ref, samples: isize, timing_count: isize, timing: *const c_void, size_count: isize, sizes: *const usize, out: *mut Ref) -> Status;
}

#[link(name = "VideoToolbox", kind = "framework")]
extern "C" {
    static kVTVideoDecoderSpecification_EnableHardwareAcceleratedVideoDecoder: Ref;
    static kVTDecompressionPropertyKey_UsingHardwareAcceleratedVideoDecoder: Ref;
    static kVTDecompressionPropertyKey_RealTime: Ref;
    fn VTDecompressionSessionCreate(allocator: Ref, format: Ref, specification: Ref, attributes: Ref, callback: *const OutputCallback, out: *mut Ref) -> Status;
    fn VTDecompressionSessionDecodeFrame(session: Ref, sample: Ref, flags: u32, frame: *mut c_void, info: *mut u32) -> Status;
    fn VTDecompressionSessionWaitForAsynchronousFrames(session: Ref) -> Status;
    fn VTDecompressionSessionInvalidate(session: Ref);
    fn VTSessionSetProperty(session: Ref, key: Ref, value: Ref) -> Status;
    fn VTSessionCopyProperty(session: Ref, key: Ref, allocator: Ref, out: *mut Ref) -> Status;
}

const FAILED: &str = "VideoToolbox could not decode the picture";
const ASSURE_MEMORY_NOW: u32 = 1;

#[derive(Default)]
struct Decoded {
    picture: Option<PixelBuffer>,
    status: Status,
}

extern "C" fn output(_: *mut c_void, frame: *mut c_void, status: Status, _: u32, image: Ref, _: CMTime, _: CMTime) {
    // SAFETY: `frame` is the `Decoded` on the stack of the decode call that is waiting.
    let decoded = unsafe { &mut *frame.cast::<Decoded>() };
    decoded.status = status;
    if status == 0 && !image.is_null() {
        // SAFETY: VideoToolbox's picture, retained to outlive the callback.
        decoded.picture = Some(unsafe { PixelBuffer::retained(image) });
    }
}

struct Session {
    session: Owned,
    format: Owned,
    hardware: bool,
}

impl Drop for Session {
    fn drop(&mut self) {
        // SAFETY: a live session; its reference is released afterwards by `Owned`.
        unsafe { VTDecompressionSessionInvalidate(self.session.0) }
    }
}

impl Session {
    fn new(sps: &[u8], pps: &[u8]) -> Result<Self, &'static str> {
        // SAFETY: every pointer is valid for the call it is given to, and every
        // object created is owned by an `Owned`.
        unsafe {
            let sets = [sps.as_ptr(), pps.as_ptr()];
            let sizes = [sps.len(), pps.len()];
            let mut format = null();
            if CMVideoFormatDescriptionCreateFromH264ParameterSets(null(), 2, sets.as_ptr(), sizes.as_ptr(), 4, &mut format) != 0 {
                return Err(FAILED);
            }
            let format = Owned(format);
            let specification = cf::dictionary(&[(kVTVideoDecoderSpecification_EnableHardwareAcceleratedVideoDecoder, cf::boolean(true))]);
            let callback = OutputCallback { call: output, context: null_mut() };
            let mut session = null();
            if VTDecompressionSessionCreate(null(), format.0, specification.0, PixelBuffer::wanted().0, &callback, &mut session) != 0 {
                return Err("VideoToolbox's decoder is unavailable");
            }
            let session = Owned(session);
            VTSessionSetProperty(session.0, kVTDecompressionPropertyKey_RealTime, cf::boolean(true));
            let mut using = null();
            VTSessionCopyProperty(session.0, kVTDecompressionPropertyKey_UsingHardwareAcceleratedVideoDecoder, null(), &mut using);
            let using = Owned(using);
            let hardware = !using.0.is_null() && CFBooleanGetValue(using.0) != 0;
            Ok(Self { session, format, hardware })
        }
    }

    fn decode(&self, data: &[u8]) -> Result<PixelBuffer, &'static str> {
        // SAFETY: the block buffer gets its own copy of `data`; `decoded` outlives the
        // decoding, which is waited for before returning.
        unsafe {
            let mut block = null();
            if CMBlockBufferCreateWithMemoryBlock(null(), null_mut(), data.len(), null(), null(), 0, data.len(), ASSURE_MEMORY_NOW, &mut block) != 0 {
                return Err(FAILED);
            }
            let block = Owned(block);
            if CMBlockBufferReplaceDataBytes(data.as_ptr().cast(), block.0, 0, data.len()) != 0 {
                return Err(FAILED);
            }
            let mut sample = null();
            let size = data.len();
            if CMSampleBufferCreateReady(null(), block.0, self.format.0, 1, 0, null(), 1, &size, &mut sample) != 0 {
                return Err(FAILED);
            }
            let sample = Owned(sample);
            let mut decoded = Decoded::default();
            let mut info = 0;
            let status = VTDecompressionSessionDecodeFrame(self.session.0, sample.0, 0, (&raw mut decoded).cast(), &mut info);
            VTDecompressionSessionWaitForAsynchronousFrames(self.session.0);
            if status != 0 || decoded.status != 0 {
                return Err(FAILED);
            }
            decoded.picture.ok_or(FAILED)
        }
    }
}

/// The NAL units of an Annex B access unit, without their start codes.
pub(crate) fn nal_units(data: &[u8]) -> impl Iterator<Item = &[u8]> {
    /// Where the next start code's `0, 0, 1` begins.
    fn start(data: &[u8], from: usize) -> Option<usize> {
        let mut at = from;
        while at + 3 <= data.len() {
            // (Three at a time: a start code can't hide behind a byte above 1.)
            match data[at + 2] {
                1 if data[at] == 0 && data[at + 1] == 0 => return Some(at),
                0 => at += 1,
                _ => at += 3,
            }
        }
        None
    }
    let mut next = start(data, 0);
    std::iter::from_fn(move || {
        let begin = next? + 3;
        next = start(data, begin);
        let mut unit = &data[begin..next.unwrap_or(data.len())];
        // (The zero that makes the next start code four bytes long.)
        while let [rest @ .., 0] = unit {
            unit = rest;
        }
        Some(unit)
    })
    .filter(|unit| !unit.is_empty())
}

/// Decodes one stream. Everything stays on the thread that calls it.
#[derive(Default)]
pub struct Decoder {
    session: Option<Session>,
    sps: Vec<u8>,
    pps: Vec<u8>,
    sample: Vec<u8>,
}

impl Decoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether the video hardware does the work (VideoToolbox has a software decoder too).
    pub fn hardware(&self) -> bool {
        self.session.as_ref().is_some_and(|s| s.hardware)
    }

    /// The picture in an Annex B access unit; none if it only has parameters.
    pub fn decode(&mut self, data: &[u8]) -> Result<Option<PixelBuffer>, &'static str> {
        self.sample.clear();
        for unit in nal_units(data) {
            match unit[0] & 0x1f {
                7 if unit != self.sps => {
                    self.sps = unit.to_vec();
                    self.session = None;
                }
                8 if unit != self.pps => {
                    self.pps = unit.to_vec();
                    self.session = None;
                }
                1 | 5 => {
                    let length = u32::try_from(unit.len()).map_err(|_| FAILED)?;
                    self.sample.extend_from_slice(&length.to_be_bytes());
                    self.sample.extend_from_slice(unit);
                }
                _ => {}
            }
        }
        if self.sample.is_empty() {
            return Ok(None);
        }
        if self.session.is_none() {
            if self.sps.is_empty() || self.pps.is_empty() {
                return Err(FAILED);
            }
            self.session = Some(Session::new(&self.sps, &self.pps)?);
        }
        self.session.as_ref().ok_or(FAILED)?.decode(&self.sample).map(Some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nal_units_lose_their_start_codes_and_padding() {
        let data = [0, 0, 0, 1, 0x67, 1, 0, 0, 1, 0x68, 2, 0, 0, 0, 1, 0x65, 7, 0, 3];
        assert_eq!(nal_units(&data).collect::<Vec<_>>(), [&[0x67, 1][..], &[0x68, 2], &[0x65, 7, 0, 3]]);
        assert_eq!(nal_units(&[0, 0, 1]).count(), 0);
        assert_eq!(nal_units(&[5, 6]).count(), 0);
    }

    /// Real H.264 from the OpenH264 encoder.
    #[test]
    fn decodes_another_encoders_stream() {
        use openh264::{
            encoder::{Encoder, EncoderConfig},
            formats::YUVBuffer,
            OpenH264API,
        };
        let (width, height) = (1280, 720);
        let mut encoder = Encoder::with_api_config(OpenH264API::from_source(), EncoderConfig::new()).unwrap();
        let mut decoder = Decoder::new();
        let mut shown = 0;
        for picture in 0..30 {
            let mut data = Vec::new();
            encoder.encode(&YUVBuffer::new(width, height)).unwrap().write_vec(&mut data);
            if data.is_empty() {
                continue;
            }
            let decoded = decoder.decode(&data).unwrap_or_else(|e| panic!("picture {picture}: {e}")).unwrap();
            assert_eq!((decoded.width(), decoded.height()), (width, height));
            assert!(decoded.surface().is_some(), "not in memory the graphics card shares");
            shown += 1;
        }
        assert!(shown > 1);
        println!("decoded on the video hardware: {}", decoder.hardware());
    }
}
