//! H.264 encoding on the video hardware with VideoToolbox, for streams watched
//! live: no reordering, a bounded rate, and pictures taken straight from the
//! memory the screen was captured into. Encoding runs beside the caller; each
//! picture's data arrives on VideoToolbox's own thread.
use crate::cf::{self, CFBooleanGetValue, Owned, Ref};
use crate::PixelBuffer;
use objc2_core_media::{CMTime, CMTimeFlags};
use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::Mutex;
use std::time::Duration;

type Status = i32;

#[link(name = "CoreMedia", kind = "framework")]
extern "C" {
    fn CMSampleBufferGetDataBuffer(sample: Ref) -> Ref;
    fn CMSampleBufferGetFormatDescription(sample: Ref) -> Ref;
    fn CMBlockBufferGetDataLength(block: Ref) -> usize;
    fn CMBlockBufferCopyDataBytes(block: Ref, offset: usize, length: usize, destination: *mut c_void) -> Status;
    fn CMVideoFormatDescriptionGetH264ParameterSetAtIndex(format: Ref, index: usize, set: *mut *const u8, size: *mut usize, count: *mut usize, length_size: *mut i32) -> Status;
}

#[link(name = "CoreVideo", kind = "framework")]
extern "C" {
    static kCVImageBufferYCbCrMatrix_ITU_R_601_4: Ref;
}

#[link(name = "VideoToolbox", kind = "framework")]
extern "C" {
    static kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder: Ref;
    static kVTCompressionPropertyKey_UsingHardwareAcceleratedVideoEncoder: Ref;
    static kVTCompressionPropertyKey_RealTime: Ref;
    static kVTCompressionPropertyKey_AllowFrameReordering: Ref;
    static kVTCompressionPropertyKey_ProfileLevel: Ref;
    static kVTProfileLevel_H264_Main_AutoLevel: Ref;
    static kVTCompressionPropertyKey_AverageBitRate: Ref;
    static kVTCompressionPropertyKey_DataRateLimits: Ref;
    static kVTCompressionPropertyKey_ExpectedFrameRate: Ref;
    static kVTCompressionPropertyKey_MaxKeyFrameInterval: Ref;
    static kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration: Ref;
    static kVTCompressionPropertyKey_YCbCrMatrix: Ref;
    static kVTEncodeFrameOptionKey_ForceKeyFrame: Ref;
    fn VTCompressionSessionCreate(
        allocator: Ref,
        width: i32,
        height: i32,
        codec: u32,
        specification: Ref,
        source_attributes: Ref,
        data_allocator: Ref,
        callback: extern "C" fn(*mut c_void, *mut c_void, Status, u32, Ref),
        context: *mut c_void,
        out: *mut Ref,
    ) -> Status;
    fn VTCompressionSessionPrepareToEncodeFrames(session: Ref) -> Status;
    fn VTCompressionSessionEncodeFrame(session: Ref, image: Ref, shown: CMTime, duration: CMTime, properties: Ref, frame: *mut c_void, info: *mut u32) -> Status;
    fn VTCompressionSessionCompleteFrames(session: Ref, until: CMTime) -> Status;
    fn VTCompressionSessionInvalidate(session: Ref);
    fn VTSessionSetProperty(session: Ref, key: Ref, value: Ref) -> Status;
    fn VTSessionCopyProperty(session: Ref, key: Ref, allocator: Ref, out: *mut Ref) -> Status;
}

const UNAVAILABLE: &str = "VideoToolbox's encoder is unavailable";
const FAILED: &str = "VideoToolbox could not encode the picture";

#[derive(Clone, Copy, Debug)]
pub struct Config {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// Bits per second.
    pub bit_rate: u32,
    /// The longest time between two key frames.
    pub keyframe_seconds: u32,
}

/// One encoded picture.
pub struct Encoded {
    /// Annex B, with the parameter sets before a key frame. Empty: the encoder left the picture out.
    pub data: Vec<u8>,
    pub keyframe: bool,
    /// Whether it was asked to be one.
    pub forced: bool,
    /// When it was captured, as given to [`Encoder::encode`].
    pub at: Duration,
}

type Deliver = Box<dyn Fn(Result<Encoded, &'static str>) + Send + Sync>;

/// A picture being encoded.
struct Pending {
    number: usize,
    at: Duration,
    forced: bool,
    /// Kept from being drawn over.
    _picture: PixelBuffer,
}

struct Context {
    deliver: Deliver,
    pending: Mutex<Vec<Pending>>,
}

impl Context {
    fn take(&self, number: usize) -> Option<Pending> {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        let at = pending.iter().position(|p| p.number == number)?;
        Some(pending.remove(at))
    }
}

pub struct Encoder {
    session: Owned,
    /// What VideoToolbox's thread is given: lives until the session is over.
    context: Box<Context>,
    config: Config,
    hardware: bool,
    next: usize,
}

// SAFETY: a VideoToolbox session may be used from any thread; `&mut` keeps calls apart.
unsafe impl Send for Encoder {}

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: a live session. Once its pictures are complete and it is invalidated,
        // no callback uses `context` any more, which is freed after this.
        unsafe {
            VTCompressionSessionCompleteFrames(self.session.0, INVALID);
            VTCompressionSessionInvalidate(self.session.0);
        }
    }
}

const INVALID: CMTime = CMTime { value: 0, timescale: 0, flags: CMTimeFlags(0), epoch: 0 };

fn time(at: Duration) -> CMTime {
    CMTime { value: i64::try_from(at.as_micros()).unwrap_or(i64::MAX), timescale: 1_000_000, flags: CMTimeFlags(1), epoch: 0 }
}

/// The most bytes in any second, half more than the average, and in any tenth of one, twice
/// it: a key frame then doesn't hold up the pictures after it. But one has to fit at all, or
/// a slow stream would show nothing until the screen happens to be simple.
fn bursts(bits: u32) -> (i32, i32) {
    const KEY_FRAME: u64 = 40_000;
    let bytes = |tenths: u64| (u64::from(bits) * tenths / 80).max(KEY_FRAME);
    let cap = |bytes: u64| i32::try_from(bytes).unwrap_or(i32::MAX);
    (cap(bytes(15)), cap(bytes(2)))
}

impl Encoder {
    /// `deliver` gets every picture given to [`Self::encode`] back, in order.
    pub fn new(config: Config, deliver: impl Fn(Result<Encoded, &'static str>) + Send + Sync + 'static) -> Result<Self, &'static str> {
        let (Ok(width), Ok(height)) = (i32::try_from(config.width), i32::try_from(config.height)) else {
            return Err(UNAVAILABLE);
        };
        let context = Box::new(Context { deliver: Box::new(deliver), pending: Mutex::default() });
        // SAFETY: `context` outlives the session (see Drop); the constants are immutable.
        unsafe {
            let specification = cf::dictionary(&[(kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder, cf::boolean(true))]);
            let mut session = null();
            let created = VTCompressionSessionCreate(
                null(),
                width,
                height,
                u32::from_be_bytes(*b"avc1"),
                specification.0,
                null(),
                null(),
                output,
                (&raw const *context).cast_mut().cast(),
                &mut session,
            );
            if created != 0 || session.is_null() {
                return Err(UNAVAILABLE);
            }
            let mut encoder = Self { session: Owned(session), context, config, hardware: false, next: 1 };
            // Each picture depends only on ones before it: none waits for a later one.
            if !encoder.set(kVTCompressionPropertyKey_AllowFrameReordering, cf::boolean(false)) {
                return Err(UNAVAILABLE);
            }
            encoder.set(kVTCompressionPropertyKey_RealTime, cf::boolean(true));
            encoder.set(kVTCompressionPropertyKey_ProfileLevel, kVTProfileLevel_H264_Main_AutoLevel);
            encoder.set(kVTCompressionPropertyKey_ExpectedFrameRate, cf::int(config.fps as i32).0);
            encoder.set(kVTCompressionPropertyKey_MaxKeyFrameInterval, cf::int((config.fps * config.keyframe_seconds).max(1) as i32).0);
            encoder.set(kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration, cf::int(config.keyframe_seconds as i32).0);
            encoder.set(kVTCompressionPropertyKey_YCbCrMatrix, kCVImageBufferYCbCrMatrix_ITU_R_601_4);
            if !encoder.apply_bit_rate(config.bit_rate) {
                return Err(UNAVAILABLE);
            }
            VTCompressionSessionPrepareToEncodeFrames(encoder.session.0);
            let mut using = null();
            VTSessionCopyProperty(encoder.session.0, kVTCompressionPropertyKey_UsingHardwareAcceleratedVideoEncoder, null(), &mut using);
            let using = Owned(using);
            encoder.hardware = !using.0.is_null() && CFBooleanGetValue(using.0) != 0;
            Ok(encoder)
        }
    }

    fn set(&self, key: Ref, value: Ref) -> bool {
        // SAFETY: a live session, one of VideoToolbox's keys and a value of its type.
        unsafe { VTSessionSetProperty(self.session.0, key, value) == 0 }
    }

    fn apply_bit_rate(&self, bits: u32) -> bool {
        // SAFETY: immutable constants of the framework.
        let (average, limits) = unsafe { (kVTCompressionPropertyKey_AverageBitRate, kVTCompressionPropertyKey_DataRateLimits) };
        let set = self.set(average, cf::int(i32::try_from(bits).unwrap_or(i32::MAX)).0);
        let ((long, short), second, tenth) = (bursts(bits), cf::float(1.0), cf::float(0.1));
        let (long, short) = (cf::int(long), cf::int(short));
        if !self.set(limits, cf::array(&[long.0, second.0, short.0, tenth.0]).0) {
            self.set(limits, cf::array(&[long.0, second.0]).0);
        }
        set
    }

    /// Whether the video hardware does the work (VideoToolbox has a software encoder too).
    pub fn hardware(&self) -> bool {
        self.hardware
    }

    /// The pictures from here on aim for `bits` a second, without a new key frame.
    pub fn set_bit_rate(&mut self, bits: u32) -> Result<(), &'static str> {
        if bits != self.config.bit_rate {
            if !self.apply_bit_rate(bits) {
                return Err(FAILED);
            }
            self.config.bit_rate = bits;
        }
        Ok(())
    }

    /// How many pictures are being encoded.
    pub fn busy(&self) -> usize {
        self.context.pending.lock().map_or(0, |pending| pending.len())
    }

    /// Start encoding `picture`, captured `at` (which only ever grows).
    pub fn encode(&mut self, picture: &PixelBuffer, at: Duration, keyframe: bool) -> Result<(), &'static str> {
        let number = self.next;
        self.next = self.next.wrapping_add(1).max(1);
        self.context.pending.lock().unwrap_or_else(|e| e.into_inner()).push(Pending { number, at, forced: keyframe, _picture: picture.clone() });
        // SAFETY: the picture stays alive in `pending` until its callback, which is given
        // its number (never a pointer to follow).
        let status = unsafe {
            let options = keyframe.then(|| cf::dictionary(&[(kVTEncodeFrameOptionKey_ForceKeyFrame, cf::boolean(true))]));
            VTCompressionSessionEncodeFrame(self.session.0, picture.as_ref(), time(at), INVALID, options.as_ref().map_or(null(), |o| o.0), number as *mut c_void, null_mut())
        };
        if status != 0 {
            self.context.take(number);
            return Err(FAILED);
        }
        Ok(())
    }

    /// Wait for the pictures being encoded: an encoder may hold the last one until another comes.
    pub fn flush(&mut self) {
        // SAFETY: a live session.
        unsafe { VTCompressionSessionCompleteFrames(self.session.0, INVALID) };
    }
}

extern "C" fn output(context: *mut c_void, number: *mut c_void, status: Status, _info: u32, sample: Ref) {
    // SAFETY: the encoder's context, alive for as long as its session (see Drop).
    let context = unsafe { &*context.cast::<Context>() };
    let Some(Pending { at, forced, _picture, .. }) = context.take(number as usize) else { return };
    let encoded = if status != 0 {
        Err(FAILED)
    } else if sample.is_null() {
        // (The rate limit left it out.)
        Ok(Encoded { data: Vec::new(), keyframe: false, forced, at })
    } else {
        // SAFETY: VideoToolbox's sample, alive during the callback.
        unsafe { annex_b(sample) }.map(|(data, keyframe)| Encoded { data, keyframe, forced, at })
    };
    (context.deliver)(encoded);
}

/// The sample's picture as Annex B, and whether it is a key frame.
///
/// # Safety
/// `sample` must be a live `CMSampleBuffer` of H.264.
unsafe fn annex_b(sample: Ref) -> Result<(Vec<u8>, bool), &'static str> {
    // SAFETY: the block and format are borrowed from the sample; the copy goes into a
    // buffer of the length asked for.
    unsafe {
        let block = CMSampleBufferGetDataBuffer(sample);
        if block.is_null() {
            return Ok((Vec::new(), false));
        }
        let length = CMBlockBufferGetDataLength(block);
        let mut units = vec![0u8; length];
        if length == 0 || CMBlockBufferCopyDataBytes(block, 0, length, units.as_mut_ptr().cast()) != 0 {
            return Err(FAILED);
        }
        if !has_unit(&units, 5) {
            return start_codes(units).map(|data| (data, false)).ok_or(FAILED);
        }
        let format = CMSampleBufferGetFormatDescription(sample);
        let mut data = Vec::with_capacity(length + 256);
        for index in 0..2 {
            let (mut set, mut size, mut count, mut prefix) = (null(), 0, 0, 0);
            if CMVideoFormatDescriptionGetH264ParameterSetAtIndex(format, index, &mut set, &mut size, &mut count, &mut prefix) != 0 || set.is_null() || prefix != 4 {
                return Err(FAILED);
            }
            data.extend_from_slice(&[0, 0, 0, 1]);
            data.extend_from_slice(std::slice::from_raw_parts(set, size));
        }
        data.extend_from_slice(&start_codes(units).ok_or(FAILED)?);
        Ok((data, true))
    }
}

/// The NAL units in `data`, each after its length in four bytes: (where the length is, the unit's range).
fn lengths(data: &[u8]) -> impl Iterator<Item = Option<(usize, std::ops::Range<usize>)>> + '_ {
    let mut at = 0;
    std::iter::from_fn(move || {
        if at >= data.len() {
            return None;
        }
        let start = at;
        let unit = data.get(start..start + 4).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as usize).filter(|&length| length > 0 && length <= data.len() - start - 4);
        at = unit.map_or(usize::MAX, |length| start + 4 + length);
        Some(unit.map(|length| (start, start + 4..start + 4 + length)))
    })
}

fn has_unit(data: &[u8], kind: u8) -> bool {
    lengths(data).flatten().any(|(_, unit)| data[unit.start] & 31 == kind)
}

/// Lengths become start codes, in place; what only describes the picture (SEI) is left out.
fn start_codes(mut data: Vec<u8>) -> Option<Vec<u8>> {
    let units = lengths(&data).collect::<Option<Vec<_>>>()?;
    let mut end = 0;
    for (start, unit) in units {
        if matches!(data[unit.start] & 31, 6 | 9) {
            continue;
        }
        let length = unit.end - start;
        data.copy_within(start..unit.end, end);
        data[end..end + 4].copy_from_slice(&[0, 0, 0, 1]);
        end += length;
    }
    data.truncate(end);
    Some(data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn lengths_become_start_codes_without_side_information() {
        let data = [0, 0, 0, 2, 0x06, 9, 0, 0, 0, 3, 0x65, 1, 2, 0, 0, 0, 1, 0x41];
        assert!(has_unit(&data, 5));
        assert_eq!(start_codes(data.to_vec()).unwrap(), [0, 0, 0, 1, 0x65, 1, 2, 0, 0, 0, 1, 0x41]);
        // A length past the end, or cut short.
        assert_eq!(start_codes(vec![0, 0, 0, 9, 0x65]), None);
        assert_eq!(start_codes(vec![0, 0]), None);
    }

    #[test]
    fn a_key_frame_fits_into_a_slow_stream() {
        assert_eq!(bursts(8_000_000), (1_500_000, 200_000));
        assert_eq!(bursts(250_000), (46_875, 40_000));
        assert_eq!(bursts(u32::MAX).0, 805_306_367);
    }

    /// A grey picture with a bright square that moves.
    pub(crate) fn picture(width: usize, height: usize, step: usize) -> PixelBuffer {
        PixelBuffer::nv12(width, height, |y, y_stride, uv, _| {
            y.fill(60);
            uv.fill(128);
            for row in y.chunks_mut(y_stride).skip(40).take(80) {
                row[40 + step * 4..][..80].fill(200);
            }
        })
        .unwrap()
    }

    #[test]
    fn a_stream_decodes_to_what_was_captured() {
        let (width, height) = (1280, 720);
        let config = Config { width: width as u32, height: height as u32, fps: 60, bit_rate: 6_000_000, keyframe_seconds: 5 };
        let (send, receive) = mpsc::channel();
        let mut encoder = Encoder::new(config, move |encoded| send.send(encoded).unwrap()).unwrap();
        for step in 0..60 {
            if step == 30 {
                encoder.set_bit_rate(3_000_000).unwrap();
            }
            encoder.encode(&picture(width, height, step), Duration::from_micros(16_667 * step as u64), step == 0 || step == 40).unwrap();
        }
        encoder.flush();
        assert_eq!(encoder.busy(), 0);
        println!("encoded on the video hardware: {}", encoder.hardware());
        drop(encoder);
        let mut decoder = crate::decode::Decoder::new();
        let (mut shown, mut before) = (0, None);
        for encoded in receive {
            let encoded = encoded.unwrap();
            assert!(before.is_none_or(|b| b < encoded.at), "out of order");
            before = Some(encoded.at);
            if encoded.data.is_empty() {
                continue;
            }
            let step = (encoded.at.as_micros() as usize + 100) / 16_667;
            if step == 0 || step == 40 {
                assert!(encoded.keyframe, "no key frame at {step}");
            }
            let decoded = decoder.decode(&encoded.data).unwrap().unwrap();
            decoded
                .read(|planes| {
                    let at = |x: usize, y: usize| i32::from(planes.first[y * planes.first_stride + x]);
                    assert!((at(80 + step * 4, 80) - 200).abs() < 20, "the square isn't where it was at {step}: {}", at(80 + step * 4, 80));
                    assert!((at(1000, 600) - 60).abs() < 20);
                })
                .unwrap();
            shown += 1;
        }
        assert!(shown >= 30, "only {shown} of 60 pictures came through");
    }

    /// Key frames of a screen full of detail, one asked for every second: each has to be gone
    /// (at two and a half times the rate) before many more pictures come.
    #[test]
    fn a_key_frame_is_no_burden() {
        let bit_rate = 10_500_000;
        let config = Config { width: 1920, height: 1080, fps: 60, bit_rate, keyframe_seconds: 5 };
        let (send, receive) = mpsc::channel();
        let mut encoder = Encoder::new(config, move |encoded| send.send(encoded).unwrap()).unwrap();
        let pages: Vec<PixelBuffer> = (0..4usize)
            .map(|page| {
                PixelBuffer::nv12(1920, 1080, |y, stride, uv, _| {
                    uv.fill(128);
                    for (row, line) in y.chunks_mut(stride).enumerate() {
                        for (x, pixel) in line.iter_mut().enumerate() {
                            // Lines of strokes, about as dense as text.
                            let stroke = ((x + page) / 2 * 7919 + row / 2 * 104_729) % 11;
                            *pixel = if row % 20 < 12 && stroke < 3 { 220 } else { 40 };
                        }
                    }
                })
                .unwrap()
            })
            .collect();
        for step in 0..240u64 {
            encoder.encode(&pages[step as usize / 4 % 4], Duration::from_micros(16_667 * step), step % 60 == 0).unwrap();
        }
        encoder.flush();
        let hardware = encoder.hardware();
        drop(encoder);
        let sizes: Vec<_> = receive.iter().map(|e| e.unwrap()).map(|e| (e.keyframe, e.data.len())).collect();
        let keys: Vec<_> = sizes.iter().filter(|(key, _)| *key).map(|(_, size)| size / 1000).collect();
        let total: usize = sizes.iter().map(|(_, size)| size).sum();
        println!("key frames of {keys:?} kB, {} kbit/s in all, video hardware: {hardware}", total * 8 / 4 / 1000);
        assert_eq!(sizes.len(), 240);
        if hardware {
            let longest = keys[1..].iter().max().copied().unwrap_or(0) * 1000 * 8 * 1000 / (bit_rate as usize * 5 / 2);
            assert!(longest < 350, "a key frame takes {longest} ms to send");
        }
    }

    /// A stream held to a low bitrate is encoded smaller than it is captured: every
    /// picture has to come out, at the encoder's size.
    #[test]
    fn a_big_picture_goes_into_a_smaller_stream() {
        let config = Config { width: 1280, height: 720, fps: 60, bit_rate: 2_100_000, keyframe_seconds: 5 };
        let (send, receive) = mpsc::channel();
        let mut encoder = Encoder::new(config, move |encoded| send.send((std::time::Instant::now(), encoded)).unwrap()).unwrap();
        // Something with detail that scrolls, as a game does.
        let scenery: Vec<PixelBuffer> = (0..60)
            .map(|step| {
                PixelBuffer::nv12(2560, 1440, |y, stride, uv, _| {
                    uv.fill(128);
                    for (row, line) in y.chunks_mut(stride).enumerate() {
                        for (x, pixel) in line.iter_mut().enumerate() {
                            *pixel = 60 + (((x + step * 12) / 24 * 37 + row / 24 * 91) % 120) as u8;
                        }
                    }
                })
                .unwrap()
            })
            .collect();
        let started = std::time::Instant::now();
        let mut given = Vec::new();
        let (mut most, mut late) = (0, 0);
        for step in 0..180u32 {
            let due = started + Duration::from_secs(1) * step / 60;
            std::thread::sleep(due.saturating_duration_since(std::time::Instant::now()));
            most = most.max(encoder.busy());
            late += usize::from(encoder.busy() >= 4);
            given.push(std::time::Instant::now());
            encoder.encode(&scenery[step as usize % 60], Duration::from_secs(1) * step / 60, step == 0).unwrap();
        }
        encoder.flush();
        let hardware = encoder.hardware();
        drop(encoder);
        let mut decoder = crate::decode::Decoder::new();
        let (mut left_out, mut bytes, mut slowest) = (0, 0, Duration::ZERO);
        for ((at, encoded), given) in receive.iter().zip(&given) {
            let encoded = encoded.unwrap();
            slowest = slowest.max(at - *given);
            bytes += encoded.data.len();
            if encoded.data.is_empty() {
                left_out += 1;
                continue;
            }
            let picture = decoder.decode(&encoded.data).unwrap().unwrap();
            assert_eq!((picture.width(), picture.height()), (1280, 720));
        }
        println!("hardware: {hardware}; of 180 pictures {left_out} left out; {} kbit/s; at most {most} at once, {late} would have waited; the slowest took {slowest:?}", bytes * 8 / 3000);
        assert!(!hardware || left_out < 18, "{left_out} of 180 pictures left out");
    }
}
