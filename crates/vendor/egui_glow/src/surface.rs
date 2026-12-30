//! RustCord: draws a video's picture into its egui texture on the graphics
//! card, straight from the memory the video hardware decoded it into (or the
//! screen was captured into). The processor neither converts nor copies it.
//!
//! The picture's planes become OpenGL textures without an upload
//! (`CGLTexImageIOSurface2D`), and one draw turns them into the RGBA texture
//! egui paints like any other. Where that fails, [`rgba`] converts instead.
#![allow(unsafe_code)]
use crate::misc_util::{compile_shader, link_program};
use glow::HasContext as _;
use macvideo::{Layout, Matrix, PixelBuffer};
use std::collections::HashMap;
use std::ffi::c_void;

/// The only kind of texture an `IOSurface` can be: its coordinates are pixels.
const RECTANGLE: u32 = glow::TEXTURE_RECTANGLE;

#[link(name = "OpenGL", kind = "framework")]
extern "C" {
    fn CGLGetCurrentContext() -> *mut c_void;
    fn CGLTexImageIOSurface2D(context: *mut c_void, target: u32, internal: u32, width: i32, height: i32, format: u32, kind: u32, surface: *const c_void, plane: u32) -> i32;
}

const VERTEX: &str = "#version 150
out vec2 at;
void main() {
    at = vec2((gl_VertexID << 1) & 2, gl_VertexID & 2);
    gl_Position = vec4(at * 2.0 - 1.0, 0.0, 1.0);
}";

/// (The first row of the target is the picture's top, as in an uploaded texture.)
const FRAGMENT: &str = "#version 150
uniform sampler2DRect first;
uniform sampler2DRect second;
uniform vec2 size;
uniform bool bgra;
uniform bool mirrored;
uniform vec3 offset;
uniform mat3 colours;
in vec2 at;
out vec4 colour;
void main() {
    vec2 pixel = (mirrored ? vec2(1.0 - at.x, at.y) : at) * size;
    if (bgra) {
        colour = vec4(texture(first, pixel).rgb, 1.0);
    } else {
        vec3 yuv = vec3(texture(first, pixel).r, texture(second, pixel * 0.5).rg);
        colour = vec4(clamp(colours * (yuv - offset), 0.0, 1.0), 1.0);
    }
}";

struct Program {
    program: glow::Program,
    /// OpenGL's core profile draws nothing without one.
    vao: glow::VertexArray,
    target: glow::Framebuffer,
    size: Option<glow::UniformLocation>,
    bgra: Option<glow::UniformLocation>,
    mirrored: Option<glow::UniformLocation>,
    offset: Option<glow::UniformLocation>,
    colours: Option<glow::UniformLocation>,
}

impl Program {
    fn new(gl: &glow::Context) -> Result<Self, String> {
        unsafe {
            let shaders = [compile_shader(gl, glow::VERTEX_SHADER, VERTEX)?, compile_shader(gl, glow::FRAGMENT_SHADER, FRAGMENT)?];
            let program = link_program(gl, shaders.iter())?;
            for shader in shaders {
                gl.detach_shader(program, shader);
                gl.delete_shader(shader);
            }
            gl.use_program(Some(program));
            gl.uniform_1_i32(gl.get_uniform_location(program, "first").as_ref(), 0);
            gl.uniform_1_i32(gl.get_uniform_location(program, "second").as_ref(), 1);
            let find = |name| gl.get_uniform_location(program, name);
            Ok(Self {
                size: find("size"),
                bgra: find("bgra"),
                mirrored: find("mirrored"),
                offset: find("offset"),
                colours: find("colours"),
                program,
                vao: gl.create_vertex_array()?,
                target: gl.create_framebuffer()?,
            })
        }
    }
}

/// What a texture is drawn from.
struct Source {
    planes: [glow::Texture; 2],
    /// The target's size, once it has its memory.
    size: Option<[usize; 2]>,
    /// The graphics card may still be reading it: kept until the next one is drawn.
    _picture: PixelBuffer,
}

#[derive(Default)]
pub(crate) struct Surfaces {
    /// `Err`: this OpenGL can't.
    program: Option<Result<Program, ()>>,
    sources: HashMap<egui::TextureId, Source>,
}

/// What `yuv` is moved by, and the matrix (by columns) that makes it RGB.
fn colours(matrix: Matrix, full_range: bool) -> ([f32; 3], [f32; 9]) {
    let (red, blue) = match matrix {
        Matrix::Bt601 => (0.299, 0.114),
        Matrix::Bt709 => (0.2126, 0.0722),
    };
    let green = 1.0 - red - blue;
    let (black, light, colour) = if full_range { (0.0, 1.0, 1.0) } else { (16.0 / 255.0, 255.0 / 219.0, 255.0 / 224.0) };
    let (u, v): (f32, f32) = (2.0 * (1.0 - blue) * colour, 2.0 * (1.0 - red) * colour);
    ([black, 128.0 / 255.0, 128.0 / 255.0], [light, light, light, 0.0, -u * blue / green, u, v, -v * red / green, 0.0])
}

impl Surfaces {
    /// Draws `picture` into `texture` (made `size` big, in `format`). False if it can't:
    /// OpenGL's state is then as before, but for the bound texture.
    #[allow(clippy::too_many_arguments)]
    pub fn draw(&mut self, gl: &glow::Context, id: egui::TextureId, texture: glow::Texture, format: u32, picture: &PixelBuffer, size: [usize; 2], mirrored: bool) -> bool {
        let program = self.program.get_or_insert_with(|| {
            Program::new(gl).map_err(|e| log::warn!("videos are converted on the processor: {e}"))
        });
        let (Ok(program), Some(surface), Some(layout)) = (program, picture.surface(), picture.layout()) else { return false };
        let (width, height) = (picture.width() as i32, picture.height() as i32);
        unsafe {
            let source = match self.sources.entry(id) {
                std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    let (Ok(first), Ok(second)) = (gl.create_texture(), gl.create_texture()) else { return false };
                    for plane in [first, second] {
                        gl.bind_texture(RECTANGLE, Some(plane));
                        for (name, value) in [
                            (glow::TEXTURE_MIN_FILTER, glow::LINEAR),
                            (glow::TEXTURE_MAG_FILTER, glow::LINEAR),
                            (glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE),
                            (glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE),
                        ] {
                            gl.tex_parameter_i32(RECTANGLE, name, value as i32);
                        }
                    }
                    entry.insert(Source { planes: [first, second], size: None, _picture: picture.clone() })
                }
            };
            let context = CGLGetCurrentContext();
            let bind = |unit: u32, internal: u32, w: i32, h: i32, format: u32, kind: u32| {
                gl.active_texture(glow::TEXTURE0 + unit);
                gl.bind_texture(RECTANGLE, Some(source.planes[unit as usize]));
                CGLTexImageIOSurface2D(context, RECTANGLE, internal, w, h, format, kind, surface, unit) == 0
            };
            let bound = !context.is_null()
                && match layout {
                    Layout::Bgra => bind(0, glow::RGBA8, width, height, glow::BGRA, glow::UNSIGNED_INT_8_8_8_8_REV),
                    Layout::Nv12 { .. } => {
                        bind(0, glow::R8, width, height, glow::RED, glow::UNSIGNED_BYTE)
                            && bind(1, glow::RG8, (width + 1) / 2, (height + 1) / 2, glow::RG, glow::UNSIGNED_BYTE)
                    }
                };
            let before = std::num::NonZeroU32::new(gl.get_parameter_i32(glow::FRAMEBUFFER_BINDING) as u32).map(glow::NativeFramebuffer);
            let drawn = bound && {
                gl.active_texture(glow::TEXTURE0);
                gl.bind_texture(glow::TEXTURE_2D, Some(texture));
                if source.size != Some(size) {
                    gl.tex_image_2d(glow::TEXTURE_2D, 0, format as i32, size[0] as i32, size[1] as i32, 0, glow::RGBA, glow::UNSIGNED_BYTE, None);
                    for (name, value) in [
                        (glow::TEXTURE_MIN_FILTER, glow::LINEAR),
                        (glow::TEXTURE_MAG_FILTER, glow::LINEAR),
                        (glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE),
                        (glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE),
                    ] {
                        gl.tex_parameter_i32(glow::TEXTURE_2D, name, value as i32);
                    }
                    source.size = Some(size);
                }
                gl.bind_framebuffer(glow::FRAMEBUFFER, Some(program.target));
                gl.framebuffer_texture_2d(glow::FRAMEBUFFER, glow::COLOR_ATTACHMENT0, glow::TEXTURE_2D, Some(texture), 0);
                let complete = gl.check_framebuffer_status(glow::FRAMEBUFFER) == glow::FRAMEBUFFER_COMPLETE;
                if complete {
                    for off in [glow::BLEND, glow::SCISSOR_TEST, glow::CULL_FACE, glow::DEPTH_TEST, glow::FRAMEBUFFER_SRGB] {
                        gl.disable(off);
                    }
                    gl.color_mask(true, true, true, true);
                    gl.viewport(0, 0, size[0] as i32, size[1] as i32);
                    gl.use_program(Some(program.program));
                    gl.uniform_2_f32(program.size.as_ref(), width as f32, height as f32);
                    gl.uniform_1_i32(program.bgra.as_ref(), i32::from(layout == Layout::Bgra));
                    gl.uniform_1_i32(program.mirrored.as_ref(), i32::from(mirrored));
                    let full_range = matches!(layout, Layout::Nv12 { full_range: true });
                    let (offset, matrix) = colours(picture.matrix().unwrap_or(Matrix::Bt601), full_range);
                    gl.uniform_3_f32_slice(program.offset.as_ref(), &offset);
                    gl.uniform_matrix_3_f32_slice(program.colours.as_ref(), false, &matrix);
                    gl.bind_vertex_array(Some(program.vao));
                    gl.draw_arrays(glow::TRIANGLES, 0, 3);
                    gl.bind_vertex_array(None);
                    gl.use_program(None);
                }
                gl.framebuffer_texture_2d(glow::FRAMEBUFFER, glow::COLOR_ATTACHMENT0, glow::TEXTURE_2D, None, 0);
                complete
            };
            gl.bind_framebuffer(glow::FRAMEBUFFER, before);
            for unit in [1, 0] {
                gl.active_texture(glow::TEXTURE0 + unit);
                gl.bind_texture(RECTANGLE, None);
            }
            if drawn {
                source._picture = picture.clone();
            } else {
                // (An error left behind would be blamed on what is drawn next.)
                while gl.get_error() != glow::NO_ERROR {}
                source.size = None;
            }
            drawn
        }
    }

    pub fn free(&mut self, gl: &glow::Context, id: egui::TextureId) {
        if let Some(source) = self.sources.remove(&id) {
            for plane in source.planes {
                unsafe { gl.delete_texture(plane) };
            }
        }
    }

    pub fn destroy(&mut self, gl: &glow::Context) {
        for id in self.sources.keys().copied().collect::<Vec<_>>() {
            self.free(gl, id);
        }
        if let Some(Ok(program)) = self.program.take() {
            unsafe {
                gl.delete_program(program.program);
                gl.delete_vertex_array(program.vao);
                gl.delete_framebuffer(program.target);
            }
        }
    }
}

/// `picture` as RGBA, `size` big (the nearest pixels), by the processor.
pub(crate) fn rgba(picture: &PixelBuffer, [w, h]: [usize; 2], mirrored: bool) -> Option<Vec<u8>> {
    let ([black, middle, _], m) = colours(picture.matrix().unwrap_or(Matrix::Bt601), matches!(picture.layout(), Some(Layout::Nv12 { full_range: true })));
    picture
        .read(|planes| {
            let mut out = Vec::with_capacity(w * h * 4);
            for y in 0..h {
                let from_y = y * planes.height / h;
                for x in 0..w {
                    let x = if mirrored { w - 1 - x } else { x };
                    let from_x = x * planes.width / w;
                    if planes.layout == Layout::Bgra {
                        let at = from_y * planes.first_stride + from_x * 4;
                        out.extend([planes.first[at + 2], planes.first[at + 1], planes.first[at], 255]);
                        continue;
                    }
                    let light = f32::from(planes.first[from_y * planes.first_stride + from_x]) / 255.0 - black;
                    let at = from_y / 2 * planes.second_stride + from_x / 2 * 2;
                    let (u, v) = (f32::from(planes.second[at]) / 255.0 - middle, f32::from(planes.second[at + 1]) / 255.0 - middle);
                    let channel = |c: usize| ((m[c] * light + m[3 + c] * u + m[6 + c] * v) * 255.0 + 0.5) as u8;
                    out.extend([channel(0), channel(1), channel(2), 255]);
                }
            }
            out
        })
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::epaint::{ImageDelta, VideoImage, VideoPixels};

    #[link(name = "OpenGL", kind = "framework")]
    extern "C" {
        fn CGLChoosePixelFormat(attributes: *const u32, format: *mut *mut c_void, count: *mut i32) -> i32;
        fn CGLCreateContext(format: *mut c_void, share: *mut c_void, context: *mut *mut c_void) -> i32;
        fn CGLSetCurrentContext(context: *mut c_void) -> i32;
    }

    extern "C" {
        fn dlsym(handle: *mut c_void, name: *const std::ffi::c_char) -> *mut c_void;
    }

    /// Red on the left half, blue on the right (BT.601).
    fn picture(w: usize, h: usize) -> PixelBuffer {
        PixelBuffer::nv12(w, h, |y, y_stride, uv, uv_stride| {
            for row in y.chunks_mut(y_stride) {
                for (x, value) in row.iter_mut().enumerate() {
                    *value = if x < w / 2 { 81 } else { 41 };
                }
            }
            for row in uv.chunks_mut(uv_stride) {
                for (x, pair) in row.chunks_exact_mut(2).enumerate() {
                    pair.copy_from_slice(if x < w / 4 { &[90, 240] } else { &[240, 110] });
                }
            }
        })
        .unwrap()
    }

    fn check(pixels: &[u8], w: usize, h: usize, mirrored: bool) {
        for y in [0, h / 2, h - 1] {
            let at = |x: usize| &pixels[(y * w + x) * 4..][..4];
            let (red, blue) = if mirrored { (at(w - 8), at(8)) } else { (at(8), at(w - 8)) };
            assert!(red[0] > 245 && red[1] < 10 && red[2] < 10 && red[3] == 255, "{red:?}");
            assert!(blue[2] > 245 && blue[0] < 10 && blue[1] < 10 && blue[3] == 255, "{blue:?}");
        }
    }

    #[test]
    fn the_processor_converts_the_same_colours() {
        let picture = picture(320, 180);
        check(&rgba(&picture, [320, 180], false).unwrap(), 320, 180, false);
        check(&rgba(&picture, [160, 90], true).unwrap(), 160, 90, true);
    }

    #[test]
    fn a_picture_is_drawn_from_the_memory_it_is_in() {
        /// kCGLPFAOpenGLProfile, kCGLOGLPVersion_3_2_Core
        const ATTRIBUTES: [u32; 3] = [99, 0x3200, 0];
        let gl = unsafe {
            let (mut format, mut count, mut context) = (std::ptr::null_mut(), 0, std::ptr::null_mut());
            assert_eq!(CGLChoosePixelFormat(ATTRIBUTES.as_ptr(), &mut format, &mut count), 0);
            assert_eq!(CGLCreateContext(format, std::ptr::null_mut(), &mut context), 0);
            assert_eq!(CGLSetCurrentContext(context), 0);
            glow::Context::from_loader_function_cstr(|name| dlsym(-2isize as *mut c_void, name.as_ptr()))
        };
        let gl = std::sync::Arc::new(gl);
        println!("{}", unsafe { gl.get_parameter_string(glow::RENDERER) });
        let mut painter = crate::Painter::new(gl.clone(), "", None, false).unwrap();
        let id = egui::TextureId::Managed(7);
        let mut show = |size: [usize; 2], mirrored: bool| {
            let image = VideoImage { size, pixels: VideoPixels::Surface(picture(320, 180)), mirrored };
            painter.set_texture(id, &ImageDelta::full(image, egui::TextureOptions::LINEAR));
            assert_eq!(unsafe { gl.get_error() }, glow::NO_ERROR);
            assert_eq!(painter.surfaces.sources[&id].size, Some(size), "drawn by the processor");
            let mut pixels = vec![0u8; size[0] * size[1] * 4];
            unsafe {
                gl.bind_texture(glow::TEXTURE_2D, painter.texture(id));
                gl.get_tex_image(glow::TEXTURE_2D, 0, glow::RGBA, glow::UNSIGNED_BYTE, glow::PixelPackData::Slice(&mut pixels));
            }
            check(&pixels, size[0], size[1], mirrored);
        };
        show([320, 180], false);
        show([320, 180], true);
        show([160, 90], false);
        painter.free_texture(id);
        assert!(painter.surfaces.sources.is_empty());
        painter.destroy();
    }
}
