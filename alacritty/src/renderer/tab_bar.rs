use std::ptr;

use log::error;

use crate::display::SizeInfo;
use crate::display::scrollbar::{Slider, Thumb};
use crate::display::tab_bar::TabBar;
use crate::gl;
use crate::gl::types::*;

use super::shader::{ShaderError, ShaderProgram, ShaderVersion};
use super::{Renderer, TextRendererProvider};

const TAB_BAR_SHADER_V: &str = include_str!("../../res/tab_bar.v.glsl");
const TAB_BAR_SHADER_F: &str = include_str!("../../res/tab_bar.f.glsl");

impl Renderer {
    fn overlay(&mut self, scrollbar: bool) -> Option<&mut OverlayRenderer> {
        let slot = if scrollbar { &mut self.scrollbar } else { &mut self.tab_bar };
        let result = slot.get_or_insert_with(|| {
            let version = match self.text_renderer {
                TextRendererProvider::Gles2(_) => ShaderVersion::Gles2,
                TextRendererProvider::Glsl3(_) => ShaderVersion::Glsl3,
            };
            OverlayRenderer::new(version, if scrollbar { 2 } else { 1 })
                .inspect_err(|err| error!("Failed to initialize Qt overlay renderer: {err}"))
        });
        result.as_mut().ok()
    }

    pub(crate) fn draw_scrollbar(&mut self, size: &SizeInfo, thumb: Thumb, slider: &mut Slider) {
        let Some(renderer) = self.overlay(true) else { return };
        let resize = renderer.dimensions != (thumb.width, thumb.height);
        if let Some(pixels) = slider.pixels(thumb, resize) {
            renderer.upload(thumb.width, thumb.height, pixels, resize);
        } else if resize {
            return;
        }

        unsafe {
            gl::BlendFunc(gl::ONE, gl::ONE_MINUS_SRC_ALPHA);
            gl::Viewport(
                thumb.x,
                size.height() as i32 - thumb.y - thumb.height,
                thumb.width,
                thumb.height,
            );
            renderer.draw();
            // GLES sets its own blend function for each text pass.
            if matches!(self.text_renderer, TextRendererProvider::Glsl3(_)) {
                gl::BlendFunc(gl::SRC1_COLOR, gl::ONE_MINUS_SRC1_COLOR);
            }
        }
        self.set_viewport(size);
    }

    /// Draw the native strip flush with the top of the surface. Returns whether its
    /// texture was updated, so the caller can damage the strip independently of the grid.
    pub fn draw_tab_bar(&mut self, size: &SizeInfo, bar: &mut TabBar) -> bool {
        let width = size.width() as GLsizei;
        let height = bar.height() as GLsizei;
        if width == 0 || height == 0 {
            return false;
        }

        let Some(renderer) = self.overlay(false) else { return false };

        // A new GL context needs the cached image even if Qt has nothing to repaint.
        let resize = renderer.dimensions != (width, height);
        let pixels = bar.pixels(resize);
        if let Some(pixels) = pixels {
            renderer.upload(width, height, pixels, resize);
        } else if resize {
            return false;
        }

        unsafe {
            // The bar has its own background. Replace the framebuffer pixels without
            // changing the text renderer's blend factors (which vary by backend).
            gl::Disable(gl::BLEND);
            gl::Viewport(0, size.height() as GLsizei - height, width, height);
            renderer.draw();
            gl::Enable(gl::BLEND);
        }
        self.set_viewport(size);
        pixels.is_some()
    }

    /// Release the strip while the window's context is current.
    pub fn clear_tab_bar(&mut self) {
        self.tab_bar = None;
    }
}

#[derive(Debug)]
pub(super) struct OverlayRenderer {
    unit: GLenum,
    program: ShaderProgram,
    vao: GLuint,
    vbo: GLuint,
    texture: GLuint,
    dimensions: (GLsizei, GLsizei),
}

impl OverlayRenderer {
    fn draw(&self) {
        unsafe {
            gl::UseProgram(self.program.id());
            gl::BindVertexArray(self.vao);
            gl::DrawArrays(gl::TRIANGLE_STRIP, 0, 4);
            gl::BindVertexArray(0);
            gl::UseProgram(0);
        }
    }

    fn new(version: ShaderVersion, index: GLint) -> Result<Self, ShaderError> {
        let unit = gl::TEXTURE0 + index as GLenum;
        let program = ShaderProgram::new(version, None, TAB_BAR_SHADER_V, TAB_BAR_SHADER_F)?;
        let sampler = program.get_uniform_location(c"bar")?;
        let mut vao = 0;
        let mut vbo = 0;
        let mut texture = 0;

        unsafe {
            // Keep the atlas on unit zero and each overlay on its own unit.
            gl::UseProgram(program.id());
            gl::Uniform1i(sampler, index);
            gl::UseProgram(0);
            gl::GenTextures(1, &mut texture);
            gl::ActiveTexture(unit);
            gl::BindTexture(gl::TEXTURE_2D, texture);
            gl::TexParameteri(gl::TEXTURE_2D, gl::TEXTURE_WRAP_S, gl::CLAMP_TO_EDGE as GLint);
            gl::TexParameteri(gl::TEXTURE_2D, gl::TEXTURE_WRAP_T, gl::CLAMP_TO_EDGE as GLint);
            gl::TexParameteri(gl::TEXTURE_2D, gl::TEXTURE_MIN_FILTER, gl::NEAREST as GLint);
            gl::TexParameteri(gl::TEXTURE_2D, gl::TEXTURE_MAG_FILTER, gl::NEAREST as GLint);
            gl::ActiveTexture(gl::TEXTURE0);

            // Unit-square texture coordinates; only the viewport changes on resize.
            let uv = gl::GetAttribLocation(program.id(), c"aUV".as_ptr()) as GLuint;
            let vertices = [0u8, 0, 0, 1, 1, 0, 1, 1];
            gl::GenVertexArrays(1, &mut vao);
            gl::GenBuffers(1, &mut vbo);
            gl::BindVertexArray(vao);
            gl::BindBuffer(gl::ARRAY_BUFFER, vbo);
            gl::BufferData(
                gl::ARRAY_BUFFER,
                vertices.len() as isize,
                vertices.as_ptr().cast(),
                gl::STATIC_DRAW,
            );
            gl::VertexAttribPointer(uv, 2, gl::UNSIGNED_BYTE, gl::FALSE, 0, ptr::null());
            gl::EnableVertexAttribArray(uv);
            gl::BindVertexArray(0);
            gl::BindBuffer(gl::ARRAY_BUFFER, 0);
        }

        Ok(Self { unit, program, vao, vbo, texture, dimensions: (0, 0) })
    }

    fn upload(&mut self, width: GLsizei, height: GLsizei, pixels: &[u8], resize: bool) {
        // GL reads the entire image directly from the borrowed QImage.
        assert_eq!(pixels.len() as u64, width as u64 * height as u64 * 4);
        unsafe {
            gl::ActiveTexture(self.unit);
            if resize {
                gl::TexImage2D(
                    gl::TEXTURE_2D,
                    0,
                    gl::RGBA as GLint,
                    width,
                    height,
                    0,
                    gl::RGBA,
                    gl::UNSIGNED_BYTE,
                    pixels.as_ptr().cast(),
                );
                self.dimensions = (width, height);
            } else {
                gl::TexSubImage2D(
                    gl::TEXTURE_2D,
                    0,
                    0,
                    0,
                    width,
                    height,
                    gl::RGBA,
                    gl::UNSIGNED_BYTE,
                    pixels.as_ptr().cast(),
                );
            }
            gl::ActiveTexture(gl::TEXTURE0);
        }
    }
}

impl Drop for OverlayRenderer {
    fn drop(&mut self) {
        unsafe {
            gl::DeleteTextures(1, &self.texture);
            gl::DeleteBuffers(1, &self.vbo);
            gl::DeleteVertexArrays(1, &self.vao);
        }
    }
}
