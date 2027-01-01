//! The panel on screen: its pixmap as a texture, shown through the block
//! dissolve over a darkened, see-through backdrop. EGL + OpenGL ES 3, set
//! up like the paint shader.

use std::rc::Rc;

use anyhow::{Context, Result, anyhow};
use glow::HasContext;
use khronos_egl as egl;
use tiny_skia::Pixmap;
use wayland_client::{Connection, Proxy, protocol::wl_surface::WlSurface};

use crate::zoom::gl::{Egl, open};

pub const VERTEX: &str = "#version 300 es
// One triangle that covers the screen.
void main() {
    vec2 p = vec2(float((gl_VertexID << 1) & 2), float(gl_VertexID & 2));
    gl_Position = vec4(p * 2.0 - 1.0, 0.0, 1.0);
}
";

const FRAGMENT: &str = include_str!("dissolve.frag");

/// EGL for one Wayland connection, loaded once and kept while connected
/// (unloading libEGL between panels is asking for trouble).
pub struct Gles {
    egl: Egl,
    display: egl::Display,
    config: egl::Config,
}

impl Gles {
    pub fn open(conn: &Connection) -> Result<Rc<Gles>> {
        let (egl, display) = open(conn)?;
        egl.bind_api(egl::OPENGL_ES_API)
            .context("no OpenGL ES in EGL")?;
        // With alpha: the game shows through the backdrop.
        #[rustfmt::skip]
        let attributes = [
            egl::SURFACE_TYPE, egl::WINDOW_BIT,
            egl::RENDERABLE_TYPE, egl::OPENGL_ES3_BIT,
            egl::RED_SIZE, 8, egl::GREEN_SIZE, 8, egl::BLUE_SIZE, 8, egl::ALPHA_SIZE, 8,
            egl::NONE,
        ];
        let config = egl
            .choose_first_config(display, &attributes)
            .context("eglChooseConfig failed")?
            .context("no EGL config for see-through OpenGL ES 3 windows")?;
        Ok(Rc::new(Gles {
            egl,
            display,
            config,
        }))
    }
}

impl Drop for Gles {
    fn drop(&mut self) {
        // Only this connection's panels use the display, and they are gone.
        let _ = self.egl.terminate(self.display);
    }
}

struct Uniforms {
    res: glow::UniformLocation,
    block: glow::UniformLocation,
    dim: glow::UniformLocation,
    grid: glow::UniformLocation,
    spot: glow::UniformLocation,
    cells: glow::UniformLocation,
    gap: glow::UniformLocation,
}

/// The mosaic cover in a frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Spot {
    /// x, y, w, h in buffer px.
    pub rect: [f32; 4],
    /// Squares along a side.
    pub cells: f32,
    /// Between squares, in buffer px.
    pub gap: f32,
}

/// An OpenGL ES 3 context drawing into a Wayland surface.
pub struct Window {
    size: (u32, u32),
    context: egl::Context,
    surface: egl::Surface,
    // Destroyed after the EGL surface that draws into it.
    window: wayland_egl::WlEglSurface,
    gles: Rc<Gles>,
}

impl Window {
    /// `size` is in buffer px.
    pub fn new(
        gles: Rc<Gles>,
        surface: &WlSurface,
        size: (u32, u32),
    ) -> Result<(Window, glow::Context)> {
        let Gles {
            egl,
            display,
            config,
        } = &*gles;
        let context = egl
            .create_context(
                *display,
                *config,
                None,
                &[egl::CONTEXT_MAJOR_VERSION, 3, egl::NONE],
            )
            .context("could not create an OpenGL ES 3 context")?;
        let window = wayland_egl::WlEglSurface::new(surface.id(), size.0 as i32, size.1 as i32)
            .context("could not create a wl_egl_window")?;
        let egl_surface = unsafe {
            egl.create_window_surface(
                *display,
                *config,
                window.ptr() as egl::NativeWindowType,
                None,
            )
        }
        .context("could not create the EGL window surface")?;
        let window = Window {
            size,
            context,
            surface: egl_surface,
            window,
            gles: gles.clone(),
        };
        window.current()?;
        // Paced by frame callbacks; swaps must not block.
        egl.swap_interval(*display, 0)
            .context("eglSwapInterval failed")?;
        let gl = unsafe {
            glow::Context::from_loader_function(|name| {
                egl.get_proc_address(name)
                    .map_or(std::ptr::null(), |f| f as *const _)
            })
        };
        Ok((window, gl))
    }

    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    pub fn current(&self) -> Result<()> {
        let g = &self.gles;
        g.egl
            .make_current(
                g.display,
                Some(self.surface),
                Some(self.surface),
                Some(self.context),
            )
            .context("eglMakeCurrent failed")
    }

    /// The surface's buffer size changed.
    pub fn resize(&mut self, size: (u32, u32)) {
        self.window.resize(size.0 as i32, size.1 as i32, 0, 0);
        self.size = size;
    }

    /// Shows what was drawn (which commits the surface).
    pub fn swap(&self) -> Result<()> {
        self.gles
            .egl
            .swap_buffers(self.gles.display, self.surface)
            .context("eglSwapBuffers failed")
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        let g = &self.gles;
        let _ = g.egl.make_current(g.display, None, None, None);
        let _ = g.egl.destroy_surface(g.display, self.surface);
        let _ = g.egl.destroy_context(g.display, self.context);
    }
}

/// Compiles and links a program; `what` names it in errors.
///
/// # Safety
/// `gl`'s context must be current.
pub unsafe fn program(
    gl: &glow::Context,
    what: &str,
    vertex: &str,
    fragment: &str,
) -> Result<glow::Program> {
    unsafe {
        let program = gl.create_program().map_err(|e| anyhow!(e))?;
        for (kind, source) in [
            (glow::VERTEX_SHADER, vertex),
            (glow::FRAGMENT_SHADER, fragment),
        ] {
            let shader = gl.create_shader(kind).map_err(|e| anyhow!(e))?;
            gl.shader_source(shader, source);
            gl.compile_shader(shader);
            if !gl.get_shader_compile_status(shader) {
                anyhow::bail!("{what} shader: {}", gl.get_shader_info_log(shader));
            }
            gl.attach_shader(program, shader);
        }
        gl.link_program(program);
        if !gl.get_program_link_status(program) {
            anyhow::bail!("{what} program: {}", gl.get_program_info_log(program));
        }
        Ok(program)
    }
}

pub struct Dissolve {
    gl: glow::Context,
    u: Uniforms,
    texture: glow::Texture,
    cover: glow::Texture,
    window: Window,
}

impl Dissolve {
    /// A GL surface of `size` buffer px on `surface`.
    pub fn new(gles: Rc<Gles>, surface: &WlSurface, size: (u32, u32)) -> Result<Dissolve> {
        let (window, gl) = Window::new(gles, surface, size)?;
        let (u, [texture, cover]) = unsafe { setup(&gl, size)? };
        Ok(Dissolve {
            gl,
            u,
            texture,
            cover,
            window,
        })
    }

    fn current(&self) -> Result<()> {
        self.window.current()
    }

    /// The surface's buffer size changed.
    pub fn resize(&mut self, size: (u32, u32)) {
        if size != self.window.size() && self.current().is_ok() {
            self.window.resize(size);
            unsafe { self.gl.viewport(0, 0, size.0 as i32, size.1 as i32) };
        }
    }

    /// Uploads the panel (premultiplied RGBA, the surface's size).
    pub fn set_panel(&mut self, pixmap: &Pixmap) {
        if self.current().is_err() {
            return;
        }
        unsafe {
            self.gl.active_texture(glow::TEXTURE0);
            self.gl.bind_texture(glow::TEXTURE_2D, Some(self.texture));
            self.gl.tex_image_2d(
                glow::TEXTURE_2D,
                0,
                glow::RGBA8 as i32,
                pixmap.width() as i32,
                pixmap.height() as i32,
                0,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(Some(pixmap.data())),
            );
        }
    }

    /// Uploads the mosaic's colours (64x32 RGBA: at rest, then lit).
    pub fn set_cover(&mut self, rgba: &[u8]) {
        let side = crate::gamebar::media::cover::SIDE as i32;
        if rgba.len() != (2 * side * side * 4) as usize || self.current().is_err() {
            return;
        }
        unsafe {
            self.gl.active_texture(glow::TEXTURE1);
            self.gl.bind_texture(glow::TEXTURE_2D, Some(self.cover));
            self.gl.tex_image_2d(
                glow::TEXTURE_2D,
                0,
                glow::RGBA8 as i32,
                2 * side,
                side,
                0,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(Some(rgba)),
            );
        }
    }

    /// Draws one frame and swaps (which commits the surface). `block` is
    /// in buffer px; `spot` is where the mosaic goes, if it is shown.
    pub fn draw(&self, block: f32, dim: f32, grid: f32, spot: Option<Spot>) -> Result<()> {
        let spot = spot.unwrap_or(Spot {
            rect: [0.0; 4],
            cells: 32.0,
            gap: 1.0,
        });
        self.current()?;
        unsafe {
            let gl = &self.gl;
            let size = self.window.size();
            gl.uniform_2_f32(Some(&self.u.res), size.0 as f32, size.1 as f32);
            gl.uniform_1_f32(Some(&self.u.block), block.max(1.0));
            gl.uniform_1_f32(Some(&self.u.dim), dim);
            gl.uniform_1_f32(Some(&self.u.grid), grid);
            gl.uniform_4_f32_slice(Some(&self.u.spot), &spot.rect);
            gl.uniform_1_f32(Some(&self.u.cells), spot.cells);
            gl.uniform_1_f32(Some(&self.u.gap), spot.gap);
            gl.draw_arrays(glow::TRIANGLES, 0, 3);
        }
        self.window.swap()
    }
}

/// Compiles the program and returns its uniforms and the panel and cover
/// textures.
unsafe fn setup(gl: &glow::Context, size: (u32, u32)) -> Result<(Uniforms, [glow::Texture; 2])> {
    unsafe {
        let program = program(gl, "dissolve", VERTEX, FRAGMENT)?;
        gl.use_program(Some(program));
        let vao = gl.create_vertex_array().map_err(|e| anyhow!(e))?;
        gl.bind_vertex_array(Some(vao));

        // Each on its own unit; an empty 1x1 image until the first upload.
        let texture = |unit: u32| -> Result<glow::Texture> {
            let texture = gl.create_texture().map_err(|e| anyhow!(e))?;
            gl.active_texture(unit);
            gl.bind_texture(glow::TEXTURE_2D, Some(texture));
            for param in [glow::TEXTURE_MIN_FILTER, glow::TEXTURE_MAG_FILTER] {
                gl.tex_parameter_i32(glow::TEXTURE_2D, param, glow::NEAREST as i32);
            }
            gl.tex_image_2d(
                glow::TEXTURE_2D,
                0,
                glow::RGBA8 as i32,
                1,
                1,
                0,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(Some(&[0, 0, 0, 0])),
            );
            Ok(texture)
        };
        let textures = [texture(glow::TEXTURE0)?, texture(glow::TEXTURE1)?];
        gl.viewport(0, 0, size.0 as i32, size.1 as i32);

        let uniform = |name: &str| {
            gl.get_uniform_location(program, name)
                .with_context(|| format!("no uniform {name}"))
        };
        gl.uniform_1_i32(Some(&uniform("panel")?), 0);
        gl.uniform_1_i32(Some(&uniform("cover")?), 1);
        let u = Uniforms {
            res: uniform("res")?,
            block: uniform("block")?,
            dim: uniform("dim")?,
            grid: uniform("grid")?,
            spot: uniform("spot")?,
            cells: uniform("cells")?,
            gap: uniform("gap")?,
        };
        Ok((u, textures))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `setup` looks every uniform up, and GLSL drops unused ones, so the
    /// shader must declare and use all of them.
    #[test]
    fn shader_declares_and_uses_the_uniforms() {
        for u in [
            "panel", "res", "block", "dim", "grid", "cover", "spot", "cells", "gap",
        ] {
            assert!(
                FRAGMENT
                    .lines()
                    .any(|l| l.starts_with("uniform") && l.contains(&format!(" {u};"))),
                "{u} not declared"
            );
            assert!(
                FRAGMENT
                    .lines()
                    .filter(|l| !l.starts_with("uniform"))
                    .any(|l| l.contains(u)),
                "{u} unused"
            );
        }
    }
}
