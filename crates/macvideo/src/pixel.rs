//! A picture in memory the processor, the graphics card and the video hardware share.
use crate::cf::{self, CFEqual, CFRetain, Owned, Ref};
use std::ffi::c_void;
use std::ptr::null;

#[link(name = "CoreVideo", kind = "framework")]
extern "C" {
    static kCVPixelBufferPixelFormatTypeKey: Ref;
    static kCVPixelBufferIOSurfacePropertiesKey: Ref;
    static kCVPixelBufferOpenGLCompatibilityKey: Ref;
    static kCVImageBufferYCbCrMatrixKey: Ref;
    static kCVImageBufferYCbCrMatrix_ITU_R_709_2: Ref;
    static kCVImageBufferYCbCrMatrix_ITU_R_601_4: Ref;
    fn CVPixelBufferCreate(allocator: Ref, width: usize, height: usize, format: u32, attributes: Ref, out: *mut Ref) -> i32;
    fn CVPixelBufferCreateWithIOSurface(allocator: Ref, surface: Ref, attributes: Ref, out: *mut Ref) -> i32;
    fn CVPixelBufferGetIOSurface(buffer: Ref) -> Ref;
    fn CVPixelBufferLockBaseAddress(buffer: Ref, flags: u64) -> i32;
    fn CVPixelBufferUnlockBaseAddress(buffer: Ref, flags: u64) -> i32;
    fn CVPixelBufferGetWidth(buffer: Ref) -> usize;
    fn CVPixelBufferGetHeight(buffer: Ref) -> usize;
    fn CVPixelBufferGetPixelFormatType(buffer: Ref) -> u32;
    fn CVPixelBufferGetPlaneCount(buffer: Ref) -> usize;
    fn CVPixelBufferGetHeightOfPlane(buffer: Ref, plane: usize) -> usize;
    fn CVPixelBufferGetBaseAddress(buffer: Ref) -> *mut u8;
    fn CVPixelBufferGetBytesPerRow(buffer: Ref) -> usize;
    fn CVPixelBufferGetBaseAddressOfPlane(buffer: Ref, plane: usize) -> *mut u8;
    fn CVPixelBufferGetBytesPerRowOfPlane(buffer: Ref, plane: usize) -> usize;
    fn CVBufferGetAttachment(buffer: Ref, key: Ref, mode: *mut u32) -> Ref;
}

#[link(name = "IOSurface", kind = "framework")]
extern "C" {
    fn IOSurfaceIncrementUseCount(surface: Ref);
    fn IOSurfaceDecrementUseCount(surface: Ref);
}

/// NV12 with brightness 16 to 235, as video has it.
pub(crate) const NV12_VIDEO: u32 = u32::from_be_bytes(*b"420v");
const NV12_FULL: u32 = u32::from_be_bytes(*b"420f");
pub(crate) const BGRA: u32 = u32::from_be_bytes(*b"BGRA");
const READ_ONLY: u64 = 1;
const FAILED: &str = "The picture's memory is unavailable";

/// How a picture's pixels are stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layout {
    /// A plane of brightness and one of colour pairs, a quarter the pixels.
    Nv12 { full_range: bool },
    Bgra,
}

/// Which standard turns a video's brightness and colours into red, green and blue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Matrix {
    Bt601,
    Bt709,
}

/// A picture's memory while it is locked for the processor.
pub struct Planes<'a> {
    pub width: usize,
    pub height: usize,
    pub layout: Layout,
    /// NV12's brightness, or all of a BGRA picture.
    pub first: &'a [u8],
    pub first_stride: usize,
    /// NV12's colour pairs; empty for BGRA.
    pub second: &'a [u8],
    pub second_stride: usize,
}

/// A `CVPixelBuffer`. Cloning it shares the picture, not its pixels.
pub struct PixelBuffer {
    buffer: Owned,
    /// The surface marked as used, so whoever lent it (the screen capture)
    /// doesn't draw the next picture into it.
    lent: Option<Ref>,
}

// SAFETY: Core Video's reference counts and locks are thread-safe, and nothing writes to
// a picture once it has been handed out as a `PixelBuffer`.
unsafe impl Send for PixelBuffer {}
// SAFETY: as above.
unsafe impl Sync for PixelBuffer {}

impl Drop for PixelBuffer {
    fn drop(&mut self) {
        if let Some(surface) = self.lent {
            // SAFETY: counted up in `lent`; `buffer` still holds the surface here.
            unsafe { IOSurfaceDecrementUseCount(surface) }
        }
    }
}

impl Clone for PixelBuffer {
    fn clone(&self) -> Self {
        // SAFETY: a live buffer.
        let copy = unsafe { Self::retained(self.buffer.0) };
        match self.lent {
            Some(surface) => copy.marked(surface),
            None => copy,
        }
    }
}

/// The same picture (not one that looks the same).
impl PartialEq for PixelBuffer {
    fn eq(&self, other: &Self) -> bool {
        self.buffer.0 == other.buffer.0
    }
}

impl std::fmt::Debug for PixelBuffer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PixelBuffer").field("width", &self.width()).field("height", &self.height()).finish_non_exhaustive()
    }
}

impl PixelBuffer {
    /// Keeps `buffer`, which its owner may release afterwards.
    ///
    /// # Safety
    /// `buffer` must be a live `CVPixelBuffer`.
    pub(crate) unsafe fn retained(buffer: Ref) -> Self {
        // SAFETY: the caller's buffer.
        Self { buffer: Owned(unsafe { CFRetain(buffer) }), lent: None }
    }

    /// Keeps the `CVPixelBufferRef` another framework handed over (a camera's picture).
    ///
    /// # Safety
    /// `buffer` must be a live `CVPixelBuffer` nothing writes to any more.
    pub unsafe fn from_raw(buffer: *const c_void) -> Self {
        // SAFETY: the caller's promise.
        unsafe { Self::retained(buffer) }
    }

    /// Takes over a reference the caller owns.
    ///
    /// # Safety
    /// `buffer` must be a live `CVPixelBuffer` with a reference to give away.
    pub(crate) unsafe fn owned(buffer: Ref) -> Self {
        Self { buffer: Owned(buffer), lent: None }
    }

    fn marked(mut self, surface: Ref) -> Self {
        // SAFETY: `buffer` holds this surface; counted down again in Drop.
        unsafe { IOSurfaceIncrementUseCount(surface) };
        self.lent = Some(surface);
        self
    }

    /// A picture in a surface that is lent: it is marked as used until dropped.
    ///
    /// # Safety
    /// `surface` must be a live `IOSurface`.
    pub(crate) unsafe fn lent(surface: Ref) -> Option<Self> {
        let mut buffer = null();
        // SAFETY: the caller's surface, which the new buffer retains.
        let created = unsafe { CVPixelBufferCreateWithIOSurface(null(), surface, null(), &mut buffer) };
        if created != 0 || buffer.is_null() {
            return None;
        }
        // SAFETY: the buffer just created.
        Some(unsafe { Self::owned(buffer) }.marked(surface))
    }

    /// What the video decoders are asked for: NV12 in memory the graphics card can draw from.
    pub(crate) fn wanted() -> Owned {
        let format = cf::int(NV12_VIDEO as i32);
        let surface = cf::dictionary(&[]);
        // SAFETY: immutable constants of the framework.
        unsafe {
            cf::dictionary(&[
                (kCVPixelBufferPixelFormatTypeKey, format.0),
                (kCVPixelBufferIOSurfacePropertiesKey, surface.0),
                (kCVPixelBufferOpenGLCompatibilityKey, cf::boolean(true)),
            ])
        }
    }

    /// A new NV12 picture, written by `fill` (brightness, its row length, colours, theirs).
    pub fn nv12(width: usize, height: usize, fill: impl FnOnce(&mut [u8], usize, &mut [u8], usize)) -> Result<Self, &'static str> {
        let mut buffer = null();
        // SAFETY: a new buffer, filled before anyone else sees it, within the sizes Core
        // Video reports while it is locked.
        unsafe {
            if CVPixelBufferCreate(null(), width, height, NV12_VIDEO, Self::wanted().0, &mut buffer) != 0 || buffer.is_null() {
                return Err(FAILED);
            }
            let picture = Self::owned(buffer);
            if CVPixelBufferLockBaseAddress(buffer, 0) != 0 {
                return Err(FAILED);
            }
            let plane = |index| {
                let stride = CVPixelBufferGetBytesPerRowOfPlane(buffer, index);
                let base = CVPixelBufferGetBaseAddressOfPlane(buffer, index);
                (!base.is_null()).then(|| (std::slice::from_raw_parts_mut(base, stride * CVPixelBufferGetHeightOfPlane(buffer, index)), stride))
            };
            let planes = plane(0).zip(plane(1));
            let filled = planes.is_some();
            if let Some(((y, y_stride), (uv, uv_stride))) = planes {
                fill(y, y_stride, uv, uv_stride);
            }
            CVPixelBufferUnlockBaseAddress(buffer, 0);
            if filled {
                Ok(picture)
            } else {
                Err(FAILED)
            }
        }
    }

    pub(crate) fn as_ref(&self) -> Ref {
        self.buffer.0
    }

    /// The `IOSurfaceRef` the picture is in, for OpenGL. Valid while this picture is.
    pub fn surface(&self) -> Option<*const c_void> {
        // SAFETY: a live buffer.
        let surface = unsafe { CVPixelBufferGetIOSurface(self.buffer.0) };
        (!surface.is_null()).then_some(surface)
    }

    pub fn width(&self) -> usize {
        // SAFETY: a live buffer.
        unsafe { CVPixelBufferGetWidth(self.buffer.0) }
    }

    pub fn height(&self) -> usize {
        // SAFETY: a live buffer.
        unsafe { CVPixelBufferGetHeight(self.buffer.0) }
    }

    pub fn layout(&self) -> Option<Layout> {
        // SAFETY: a live buffer.
        match unsafe { CVPixelBufferGetPixelFormatType(self.buffer.0) } {
            NV12_VIDEO => Some(Layout::Nv12 { full_range: false }),
            NV12_FULL => Some(Layout::Nv12 { full_range: true }),
            BGRA => Some(Layout::Bgra),
            _ => None,
        }
    }

    /// The colour standard the picture says it has; none if it doesn't say (or it's neither).
    pub fn matrix(&self) -> Option<Matrix> {
        // SAFETY: a live buffer; the attachment is borrowed from it and compared at once.
        unsafe {
            let matrix = CVBufferGetAttachment(self.buffer.0, kCVImageBufferYCbCrMatrixKey, std::ptr::null_mut());
            if matrix.is_null() {
                None
            } else if CFEqual(matrix, kCVImageBufferYCbCrMatrix_ITU_R_709_2) != 0 {
                Some(Matrix::Bt709)
            } else if CFEqual(matrix, kCVImageBufferYCbCrMatrix_ITU_R_601_4) != 0 {
                Some(Matrix::Bt601)
            } else {
                None
            }
        }
    }

    /// The pixels, for the processor, while `read` runs.
    pub fn read<R>(&self, read: impl FnOnce(&Planes<'_>) -> R) -> Result<R, &'static str> {
        let layout = self.layout().ok_or(FAILED)?;
        let buffer = self.buffer.0;
        /// Unlocks even if `read` panics.
        struct Lock(Ref);
        impl Drop for Lock {
            fn drop(&mut self) {
                // SAFETY: locked below with the same flags.
                unsafe { CVPixelBufferUnlockBaseAddress(self.0, READ_ONLY) };
            }
        }
        // SAFETY: the memory is read only while locked, within the sizes Core Video reports.
        unsafe {
            if CVPixelBufferLockBaseAddress(buffer, READ_ONLY) != 0 {
                return Err(FAILED);
            }
            let _lock = Lock(buffer);
            let slice = |base: *mut u8, stride: usize, rows: usize| (!base.is_null()).then(|| std::slice::from_raw_parts(base.cast_const(), stride * rows));
            let (width, height) = (self.width(), self.height());
            let (first, first_stride, second, second_stride) = match layout {
                Layout::Bgra => {
                    let stride = CVPixelBufferGetBytesPerRow(buffer);
                    (slice(CVPixelBufferGetBaseAddress(buffer), stride, height).ok_or(FAILED)?, stride, &[][..], 0)
                }
                Layout::Nv12 { .. } => {
                    if CVPixelBufferGetPlaneCount(buffer) != 2 {
                        return Err(FAILED);
                    }
                    let plane = |index| {
                        let stride = CVPixelBufferGetBytesPerRowOfPlane(buffer, index);
                        slice(CVPixelBufferGetBaseAddressOfPlane(buffer, index), stride, CVPixelBufferGetHeightOfPlane(buffer, index)).map(|bytes| (bytes, stride))
                    };
                    let (y, y_stride) = plane(0).ok_or(FAILED)?;
                    let (uv, uv_stride) = plane(1).ok_or(FAILED)?;
                    (y, y_stride, uv, uv_stride)
                }
            };
            Ok(read(&Planes { width, height, layout, first, first_stride, second, second_stride }))
        }
    }

    /// The picture as RGBA, row by row (for saving it as a file).
    pub fn rgba(&self) -> Result<Vec<u8>, &'static str> {
        // (Not said: HD video is 709, smaller 601, as players take it.)
        let matrix = self.matrix().unwrap_or(if self.height() >= 720 { Matrix::Bt709 } else { Matrix::Bt601 });
        self.read(|p| {
            let mut out = Vec::with_capacity(p.width * p.height * 4);
            for y in 0..p.height {
                let first = &p.first[y * p.first_stride..];
                match p.layout {
                    Layout::Bgra => out.extend(first.chunks_exact(4).take(p.width).flat_map(|c| [c[2], c[1], c[0], 255])),
                    Layout::Nv12 { full_range } => {
                        let colours = &p.second[y / 2 * p.second_stride..];
                        let (black, light, colour) = if full_range { (0.0, 1.0, 1.0) } else { (16.0, 255.0 / 219.0, 255.0 / 224.0) };
                        let (rv, gu, gv, bu) = match matrix {
                            Matrix::Bt601 => (1.402, 0.344_136, 0.714_136, 1.772),
                            Matrix::Bt709 => (1.5748, 0.187_324, 0.468_124, 1.8556),
                        };
                        for x in 0..p.width {
                            let l = (f32::from(first[x]) - black) * light;
                            let u = (f32::from(colours[x / 2 * 2]) - 128.0) * colour;
                            let v = (f32::from(colours[x / 2 * 2 + 1]) - 128.0) * colour;
                            // (`as` keeps each within 0 to 255.)
                            out.extend([(l + rv * v + 0.5) as u8, (l - gu * u - gv * v + 0.5) as u8, (l + bu * u + 0.5) as u8, 255]);
                        }
                    }
                }
            }
            out
        })
    }
}

#[cfg(test)]
mod rgba_tests {
    use super::*;

    #[test]
    fn a_grey_picture_is_grey() {
        let grey = PixelBuffer::nv12(16, 16, |y, _, uv, _| {
            y.fill(126);
            uv.fill(128);
        })
        .unwrap();
        let rgba = grey.rgba().unwrap();
        assert_eq!(rgba.len(), 16 * 16 * 4);
        assert_eq!(rgba[..4], [128, 128, 128, 255]);
    }
}
