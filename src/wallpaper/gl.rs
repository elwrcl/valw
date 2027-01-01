//! Pictures, flat colours and labels as quads in OpenGL ES 3, and the block
//! dissolve over the whole scene while it opens and closes.

use std::rc::Rc;

use anyhow::{Context, Result, anyhow};
use glow::HasContext;
use image::RgbImage;
use tiny_skia::Pixmap;
use wayland_client::protocol::wl_surface::WlSurface;

use super::carousel::Rect;
use crate::gamebar::panel::gl::{Gles, VERTEX, Window, program};

const QUAD_VERTEX: &str = "#version 300 es
uniform vec4 rect;  // x, y, w, h from the top-left, in buffer px
uniform vec4 part;  // the shown part of the texture
uniform vec2 res;
uniform float up;   // -1 on screen, 1 into a texture (its first row on top)
out vec2 uv;
void main() {
    vec2 corner = vec2(float(gl_VertexID & 1), float(gl_VertexID >> 1));
    uv = part.xy + corner * part.zw;
    vec2 p = (rect.xy + corner * rect.zw) / res * 2.0 - 1.0;
    gl_Position = vec4(p.x, p.y * up, 0.0, 1.0);
}
";

const QUAD_FRAGMENT: &str = "#version 300 es
precision highp float;
uniform sampler2D image;
uniform vec4 tint;  // premultiplied
in vec2 uv;
out vec4 color;
void main() {
    color = texture(image, uv) * tint;
}
";

const BLOCKS: &str = "#version 300 es
precision highp float;
uniform sampler2D scene;
uniform vec2 res;
uniform float block;
uniform float fade;
out vec4 color;
void main() {
    vec2 frag = vec2(gl_FragCoord.x, res.y - gl_FragCoord.y);
    ivec2 texel = ivec2((floor(frag / block) + 0.5) * block);
    color = texelFetch(scene, min(texel, textureSize(scene, 0) - 1), 0) * fade;
}
";

/// An image on the GPU and its size.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Image {
    texture: glow::Texture,
    pub size: (u32, u32),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Fill {
    Colour([f32; 3]),
    /// Covers the quad; what sticks out is cut off evenly.
    Picture(Image),
}

/// In buffer px.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Quad {
    pub rect: Rect,
    pub fill: Fill,
    pub alpha: f32,
}

/// The part (x, y, w, h in 0..1) of an image of `image` size that covers a
/// quad of `quad` size.
fn cover(image: (u32, u32), quad: (f32, f32)) -> [f32; 4] {
    let (iw, ih) = (image.0.max(1) as f32, image.1.max(1) as f32);
    let k = (quad.0 / iw).max(quad.1 / ih).max(f32::EPSILON);
    let (w, h) = ((quad.0 / k / iw).min(1.0), (quad.1 / k / ih).min(1.0));
    [(1.0 - w) / 2.0, (1.0 - h) / 2.0, w, h]
}

struct QuadProgram {
    program: glow::Program,
    rect: glow::UniformLocation,
    part: glow::UniformLocation,
    res: glow::UniformLocation,
    up: glow::UniformLocation,
    tint: glow::UniformLocation,
}

struct BlockProgram {
    program: glow::Program,
    res: glow::UniformLocation,
    block: glow::UniformLocation,
    fade: glow::UniformLocation,
}

pub struct Scene {
    gl: glow::Context,
    quads: QuadProgram,
    blocks: BlockProgram,
    /// Flat colours are this one white texel, tinted.
    white: glow::Texture,
    /// The scene as a texture, for the dissolve.
    frame: glow::Framebuffer,
    frame_texture: glow::Texture,
    window: Window,
}

impl Scene {
    /// `size` is in buffer px.
    pub fn new(gles: Rc<Gles>, surface: &WlSurface, size: (u32, u32)) -> Result<Scene> {
        let (window, gl) = Window::new(gles, surface, size)?;
        unsafe {
            let uniform = |program: glow::Program, name: &str| {
                gl.get_uniform_location(program, name)
                    .with_context(|| format!("no uniform {name}"))
            };
            let p = program(&gl, "wallpaper", QUAD_VERTEX, QUAD_FRAGMENT)?;
            let quads = QuadProgram {
                program: p,
                rect: uniform(p, "rect")?,
                part: uniform(p, "part")?,
                res: uniform(p, "res")?,
                up: uniform(p, "up")?,
                tint: uniform(p, "tint")?,
            };
            let p = program(&gl, "wallpaper blocks", VERTEX, BLOCKS)?;
            let blocks = BlockProgram {
                program: p,
                res: uniform(p, "res")?,
                block: uniform(p, "block")?,
                fade: uniform(p, "fade")?,
            };
            let vao = gl.create_vertex_array().map_err(|e| anyhow!(e))?;
            gl.bind_vertex_array(Some(vao));
            gl.active_texture(glow::TEXTURE0);
            // Rows of RGB images aren't padded.
            gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
            gl.enable(glow::BLEND);
            gl.blend_func(glow::ONE, glow::ONE_MINUS_SRC_ALPHA);

            let white = texture(&gl, glow::NEAREST)?;
            upload(&gl, glow::RGBA8, glow::RGBA, (1, 1), Some(&[255; 4]));
            let frame_texture = texture(&gl, glow::NEAREST)?;
            upload(&gl, glow::RGBA8, glow::RGBA, size, None);
            let frame = gl.create_framebuffer().map_err(|e| anyhow!(e))?;
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(frame));
            gl.framebuffer_texture_2d(
                glow::FRAMEBUFFER,
                glow::COLOR_ATTACHMENT0,
                glow::TEXTURE_2D,
                Some(frame_texture),
                0,
            );
            gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            Ok(Scene {
                gl,
                quads,
                blocks,
                white,
                frame,
                frame_texture,
                window,
            })
        }
    }

    pub fn resize(&mut self, size: (u32, u32)) {
        if size == self.window.size() || self.window.current().is_err() {
            return;
        }
        self.window.resize(size);
        unsafe {
            self.gl
                .bind_texture(glow::TEXTURE_2D, Some(self.frame_texture));
            upload(&self.gl, glow::RGBA8, glow::RGBA, size, None);
        }
    }

    /// A preview; smooth at any smaller size.
    pub fn picture(&self, img: &RgbImage) -> Result<Image> {
        self.window.current()?;
        unsafe {
            let texture = texture(&self.gl, glow::LINEAR)?;
            self.gl.tex_parameter_i32(
                glow::TEXTURE_2D,
                glow::TEXTURE_MIN_FILTER,
                glow::LINEAR_MIPMAP_LINEAR as i32,
            );
            upload(
                &self.gl,
                glow::RGB8,
                glow::RGB,
                img.dimensions(),
                Some(img.as_raw()),
            );
            self.gl.generate_mipmap(glow::TEXTURE_2D);
            Ok(Image {
                texture,
                size: img.dimensions(),
            })
        }
    }

    /// Something drawn with tiny-skia, to be shown pixel for pixel.
    pub fn label(&self, pixmap: &Pixmap) -> Result<Image> {
        self.window.current()?;
        let size = (pixmap.width(), pixmap.height());
        unsafe {
            let texture = texture(&self.gl, glow::NEAREST)?;
            upload(&self.gl, glow::RGBA8, glow::RGBA, size, Some(pixmap.data()));
            Ok(Image { texture, size })
        }
    }

    pub fn delete(&self, image: Image) {
        if self.window.current().is_ok() {
            unsafe { self.gl.delete_texture(image.texture) };
        }
    }

    /// Draws `quads` in order and shows them; through blocks of `block`
    /// buffer px and at `fade` opacity unless those are 1.
    pub fn draw(&self, quads: &[Quad], block: f32, fade: f32) -> Result<()> {
        self.window.current()?;
        let gl = &self.gl;
        let size = self.window.size();
        let res = (size.0 as f32, size.1 as f32);
        let direct = block <= 1.0 && fade >= 1.0;
        unsafe {
            gl.viewport(0, 0, size.0 as i32, size.1 as i32);
            gl.bind_framebuffer(glow::FRAMEBUFFER, (!direct).then_some(self.frame));
            gl.clear_color(0.0, 0.0, 0.0, 0.0);
            gl.clear(glow::COLOR_BUFFER_BIT);
            let u = &self.quads;
            gl.use_program(Some(u.program));
            gl.uniform_2_f32(Some(&u.res), res.0, res.1);
            gl.uniform_1_f32(Some(&u.up), if direct { -1.0 } else { 1.0 });
            for q in quads {
                let r = q.rect;
                let (texture, part, [red, green, blue]) = match q.fill {
                    Fill::Colour(c) => (self.white, [0.0, 0.0, 1.0, 1.0], c),
                    Fill::Picture(i) => (i.texture, cover(i.size, (r.w, r.h)), [1.0; 3]),
                };
                let a = q.alpha;
                gl.bind_texture(glow::TEXTURE_2D, Some(texture));
                gl.uniform_4_f32(Some(&u.rect), r.x, r.y, r.w, r.h);
                gl.uniform_4_f32_slice(Some(&u.part), &part);
                gl.uniform_4_f32(Some(&u.tint), red * a, green * a, blue * a, a);
                gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
            }
            if !direct {
                gl.bind_framebuffer(glow::FRAMEBUFFER, None);
                gl.clear(glow::COLOR_BUFFER_BIT);
                let u = &self.blocks;
                gl.use_program(Some(u.program));
                gl.uniform_2_f32(Some(&u.res), res.0, res.1);
                gl.uniform_1_f32(Some(&u.block), block.max(1.0));
                gl.uniform_1_f32(Some(&u.fade), fade);
                gl.bind_texture(glow::TEXTURE_2D, Some(self.frame_texture));
                gl.draw_arrays(glow::TRIANGLES, 0, 3);
            }
        }
        self.window.swap()
    }
}

/// A new, bound texture.
unsafe fn texture(gl: &glow::Context, filter: u32) -> Result<glow::Texture> {
    unsafe {
        let texture = gl.create_texture().map_err(|e| anyhow!(e))?;
        gl.bind_texture(glow::TEXTURE_2D, Some(texture));
        for (param, value) in [
            (glow::TEXTURE_MIN_FILTER, filter),
            (glow::TEXTURE_MAG_FILTER, filter),
            (glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE),
            (glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE),
        ] {
            gl.tex_parameter_i32(glow::TEXTURE_2D, param, value as i32);
        }
        Ok(texture)
    }
}

/// Fills the bound texture.
unsafe fn upload(
    gl: &glow::Context,
    internal: u32,
    format: u32,
    size: (u32, u32),
    data: Option<&[u8]>,
) {
    unsafe {
        gl.tex_image_2d(
            glow::TEXTURE_2D,
            0,
            internal as i32,
            size.0 as i32,
            size.1 as i32,
            0,
            format,
            glow::UNSIGNED_BYTE,
            glow::PixelUnpackData::Slice(data),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pictures_cover_their_quad() {
        assert_eq!(cover((960, 600), (480.0, 300.0)), [0.0, 0.0, 1.0, 1.0]);
        // Twice as wide as needed: a quarter is cut on each side.
        assert_eq!(cover((1000, 500), (100.0, 100.0)), [0.25, 0.0, 0.5, 1.0]);
        assert_eq!(cover((500, 1000), (100.0, 100.0)), [0.0, 0.25, 1.0, 0.5]);
        assert!(cover((0, 0), (0.0, 0.0)).iter().all(|v| v.is_finite()));
    }
}
