//! Kitty image compositing in the grid viewport.

use std::collections::{HashMap, VecDeque};
use std::mem::size_of_val;
use std::ptr;
use std::sync::{Arc, Weak};

use ahash::RandomState;
use log::error;

use alacritty_terminal::graphics::{Pixels, Quad};

use crate::display::SizeInfo;
use crate::display::content::RenderableCell;
use crate::gl;
use crate::gl::types::*;

use super::shader::{ShaderError, ShaderProgram, ShaderVersion};
use super::text::{self, GlyphCache, Layer, TextRenderer};
use super::{Renderer, TextRendererProvider};

// The glyph atlas and the two Plasma overlays own units 0 through 2.
const IMAGE_UNIT: GLint = 3;
const MAX_BATCH: usize = 1024 * 6;
const MAX_TEXTURES: usize = 4096;

impl Renderer {
    /// Draw placements in (z, image id) order, interleaving the two text passes as needed.
    pub fn draw_grid(
        &mut self,
        size_info: &SizeInfo,
        glyph_cache: &mut GlyphCache,
        cells: impl Iterator<Item = RenderableCell>,
        images: &[Quad],
        cache_bytes: usize,
    ) {
        if images.is_empty() {
            if let Some(Ok(renderer)) = &mut self.images {
                renderer.cache.prepare(cache_bytes);
            }
            return self.draw_cells(size_info, glyph_cache, cells);
        }

        let Ok(renderer) = self.images.get_or_insert_with(|| {
            let version = match self.text_renderer {
                TextRendererProvider::Gles2(_) => ShaderVersion::Gles2,
                TextRendererProvider::Glsl3(_) => ShaderVersion::Glsl3,
            };
            ImageRenderer::new(version)
                .map(Box::new)
                .inspect_err(|err| error!("Failed to initialize image renderer: {err}"))
        }) else {
            return self.draw_cells(size_info, glyph_cache, cells);
        };
        renderer.cache.prepare(cache_bytes);

        let (below, rest) = images.split_at(images.partition_point(|quad| quad.z < i32::MIN / 2));
        let (middle, above) = rest.split_at(rest.partition_point(|quad| quad.z < 0));
        self.draw_images(size_info, below);
        if middle.is_empty() {
            self.draw_cells(size_info, glyph_cache, cells);
        } else {
            // Complete *all* background batches before drawing the middle layer. A batch
            // boundary (atlas switch or capacity) need not coincide with an image edge.
            let cells: Vec<_> = cells.collect();
            match &mut self.text_renderer {
                TextRendererProvider::Gles2(r) => r.draw_backgrounds(size_info, &cells),
                TextRendererProvider::Glsl3(r) => r.draw_backgrounds(size_info, &cells),
            }
            self.draw_images(size_info, middle);
            let cells = cells.into_iter();
            match &mut self.text_renderer {
                TextRendererProvider::Gles2(r) => {
                    r.draw_cells(size_info, glyph_cache, cells, Layer::Foreground)
                },
                TextRendererProvider::Glsl3(r) => {
                    r.draw_cells(size_info, glyph_cache, cells, Layer::Foreground)
                },
            }
        }
        self.draw_images(size_info, above);
    }

    fn draw_images(&mut self, size: &SizeInfo, images: &[Quad]) {
        if images.is_empty() {
            return;
        }
        let Some(Ok(renderer)) = &mut self.images else { return };
        renderer.draw(size, images);
        self.restore_text_blend();
    }
}

#[derive(Debug)]
pub(super) struct ImageRenderer {
    program: ShaderProgram,
    projection: GLint,
    vao: GLuint,
    vbo: GLuint,
    max_side: u32,
    vertices: Vec<[f32; 4]>,
    cache: TextureCache,
}

impl ImageRenderer {
    fn new(version: ShaderVersion) -> Result<Self, ShaderError> {
        let program = ShaderProgram::new(
            version,
            None,
            include_str!("../../res/image.v.glsl"),
            include_str!("../../res/image.f.glsl"),
        )?;
        let projection = program.get_uniform_location(c"projection")?;
        let sampler = program.get_uniform_location(c"pixels")?;
        let mut vao = 0;
        let mut vbo = 0;
        let mut max_side = 0;
        unsafe {
            gl::GetIntegerv(gl::MAX_TEXTURE_SIZE, &mut max_side);
            gl::UseProgram(program.id());
            gl::Uniform1i(sampler, IMAGE_UNIT);
            gl::UseProgram(0);

            let vertex = gl::GetAttribLocation(program.id(), c"vertex".as_ptr()) as GLuint;
            gl::GenVertexArrays(1, &mut vao);
            gl::GenBuffers(1, &mut vbo);
            gl::BindVertexArray(vao);
            gl::BindBuffer(gl::ARRAY_BUFFER, vbo);
            gl::VertexAttribPointer(vertex, 4, gl::FLOAT, gl::FALSE, 0, ptr::null());
            gl::EnableVertexAttribArray(vertex);
            gl::BindVertexArray(0);
            gl::BindBuffer(gl::ARRAY_BUFFER, 0);
        }

        // Limit an individual upload to 64 MiB even on GPUs with very large textures.
        let max_side = (max_side as u32).min(4096);
        Ok(Self {
            program,
            projection,
            vao,
            vbo,
            max_side,
            vertices: Vec::new(),
            cache: TextureCache::default(),
        })
    }

    fn draw(&mut self, size: &SizeInfo, images: &[Quad]) {
        unsafe {
            gl::UseProgram(self.program.id());
            text::update_projection(self.projection, size);
            gl::BindVertexArray(self.vao);
            gl::BindBuffer(gl::ARRAY_BUFFER, self.vbo);
            gl::ActiveTexture(gl::TEXTURE0 + IMAGE_UNIT as GLenum);
            gl::BlendFunc(gl::ONE, gl::ONE_MINUS_SRC_ALPHA);
        }

        // Never reorder overlapping placements. Consecutive placeholders for a single
        // image normally cost one texture lookup, one buffer upload and one draw call.
        for run in images.chunk_by(|a, b| Arc::ptr_eq(&a.pixels, &b.pixels)) {
            let pixels = &run[0].pixels;
            let mut pending = None;
            for quad in run {
                for_each_tile(quad, self.max_side, |tile, dest, uv| {
                    if pending != Some(tile) || self.vertices.len() == MAX_BATCH {
                        if let Some(previous) = pending {
                            self.flush(pixels, previous);
                        }
                        pending = Some(tile);
                    }
                    let [left, top, right, bottom] = dest;
                    let [u, v, s, t] = uv;
                    self.vertices.extend_from_slice(&[
                        [left, top, u, v],
                        [left, bottom, u, t],
                        [right, top, s, v],
                        [right, top, s, v],
                        [left, bottom, u, t],
                        [right, bottom, s, t],
                    ]);
                });
            }
            if let Some(tile) = pending {
                self.flush(pixels, tile);
            }
        }

        unsafe {
            gl::BindTexture(gl::TEXTURE_2D, 0);
            gl::ActiveTexture(gl::TEXTURE0);
            gl::BindBuffer(gl::ARRAY_BUFFER, 0);
            gl::BindVertexArray(0);
            gl::UseProgram(0);
        }
    }

    fn flush(&mut self, pixels: &Arc<Pixels>, tile: Tile) {
        // An uncached texture must live through DrawArrays, but not through the next batch.
        let _transient = self.cache.bind(pixels, tile);
        unsafe {
            gl::BufferData(
                gl::ARRAY_BUFFER,
                size_of_val(self.vertices.as_slice()) as isize,
                self.vertices.as_ptr().cast(),
                gl::STREAM_DRAW,
            );
            gl::DrawArrays(gl::TRIANGLES, 0, self.vertices.len() as GLsizei);
        }
        self.vertices.clear();
    }
}

impl Drop for ImageRenderer {
    fn drop(&mut self) {
        unsafe {
            gl::DeleteBuffers(1, &self.vbo);
            gl::DeleteVertexArrays(1, &self.vao);
        }
    }
}

/// Source pixel bounds, including any filtering border.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
struct Tile {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

impl Tile {
    fn bytes(self) -> usize {
        self.width as usize * self.height as usize * 4
    }
}

fn for_each_tile(quad: &Quad, limit: u32, mut emit: impl FnMut(Tile, [f32; 4], [f32; 4])) {
    let (width, height) = (quad.pixels.width, quad.pixels.height);
    let [x, y, w, h] = quad.dest;
    let [u, v, s, t] = quad.uv;
    if width <= limit && height <= limit {
        emit(Tile { x: 0, y: 0, width, height }, [x, y, x + w, y + h], [u, v, u + s, v + t]);
        return;
    }

    // Split only the visible region. One neighboring texel on either side gives linear
    // interpolation the same samples at tile boundaries as in an unsplit texture.
    let columns = spans(width, limit, u, s, x, w);
    for row in spans(height, limit, v, t, y, h) {
        for col in columns.clone() {
            let tile = Tile { x: col.start, y: row.start, width: col.len, height: row.len };
            let dest = [col.left, row.left, col.right, row.right];
            let uv = [col.u, row.u, col.v, row.v];
            emit(tile, dest, uv);
        }
    }
}

struct Span {
    start: u32,
    len: u32,
    left: f32,
    right: f32,
    u: f32,
    v: f32,
}

fn spans(
    size: u32,
    limit: u32,
    uv: f32,
    extent: f32,
    offset: f32,
    length: f32,
) -> impl Iterator<Item = Span> + Clone {
    let step = if size <= limit { size } else { limit - 2 };
    let first = uv as f64 * size as f64;
    let width = extent as f64 * size as f64;
    let last = (first + width).min(size as f64);
    let range = first as u32 / step..(last.ceil() as u32).div_ceil(step);
    range.map(move |index| {
        let inner = index * step;
        let start = inner.saturating_sub(1);
        let end = (inner + step + 1).min(size);
        let len = end - start;
        let lo = first.max(inner as f64);
        let hi = last.min((inner + step) as f64);
        let position = |p: f64| (offset as f64 + (p - first) / width * length as f64) as f32;
        let texcoord = |p: f64| ((p - start as f64) / len as f64) as f32;
        Span {
            start,
            len,
            left: position(lo),
            right: position(hi),
            u: texcoord(lo),
            v: texcoord(hi),
        }
    })
}

// A Weak keeps the allocation address unique without retaining the image data. Protocol
// IDs alone would collide across sessions, replacement images and animation frames.
type Key = (usize, Tile);

#[derive(Debug, Default)]
struct TextureCache {
    textures: HashMap<Key, Texture, RandomState>,
    clock: VecDeque<Key>,
    bytes: usize,
    limit: usize,
    scratch: Vec<[u8; 4]>,
}

impl TextureCache {
    fn prepare(&mut self, limit: usize) {
        self.limit = limit;
        // Reclaim expired images incrementally, even when a tab goes back to plain text.
        for _ in 0..self.clock.len().min(8) {
            let key = self.clock.pop_front().unwrap();
            if self.textures[&key].pixels.strong_count() == 0 {
                self.remove(key);
            } else {
                self.clock.push_back(key);
            }
        }
        self.trim(limit, MAX_TEXTURES);
    }

    fn remove(&mut self, key: Key) {
        self.textures.remove(&key);
        self.bytes -= key.1.bytes();
    }

    fn trim(&mut self, bytes: usize, count: usize) {
        // Second-chance eviction: hits only update a bit, not a linked list.
        while self.bytes > bytes || self.clock.len() > count {
            let key = self.clock.pop_front().unwrap();
            let texture = self.textures.get_mut(&key).unwrap();
            if texture.used && texture.pixels.strong_count() != 0 {
                texture.used = false;
                self.clock.push_back(key);
            } else {
                self.remove(key);
            }
        }
    }

    fn bind(&mut self, pixels: &Arc<Pixels>, tile: Tile) -> Option<Texture> {
        let key = (Arc::as_ptr(pixels) as usize, tile);
        if let Some(texture) = self.textures.get_mut(&key) {
            texture.used = true;
            unsafe { gl::BindTexture(gl::TEXTURE_2D, texture.id) };
            return None;
        }

        let bytes = tile.bytes();
        if bytes > self.limit {
            return Some(Texture::upload(pixels, tile, &mut self.scratch));
        }
        self.trim(self.limit - bytes, MAX_TEXTURES - 1);
        let texture = Texture::upload(pixels, tile, &mut self.scratch);
        self.textures.insert(key, texture);
        self.clock.push_back(key);
        self.bytes += bytes;
        None
    }
}

#[derive(Debug)]
struct Texture {
    id: GLuint,
    pixels: Weak<Pixels>,
    used: bool,
}

impl Texture {
    fn upload(pixels: &Arc<Pixels>, tile: Tile, scratch: &mut Vec<[u8; 4]>) -> Self {
        let mut id = 0;
        let stride = pixels.width as usize * 4;
        let start = tile.y as usize * stride;
        let rows = &pixels.rgba[start..start + tile.height as usize * stride];
        // Opaque contiguous textures can be uploaded straight from the terminal snapshot.
        let direct = tile.width == pixels.width && rows.chunks_exact(4).all(|p| p[3] == 255);
        unsafe {
            gl::GenTextures(1, &mut id);
            gl::BindTexture(gl::TEXTURE_2D, id);
            gl::TexParameteri(gl::TEXTURE_2D, gl::TEXTURE_WRAP_S, gl::CLAMP_TO_EDGE as GLint);
            gl::TexParameteri(gl::TEXTURE_2D, gl::TEXTURE_WRAP_T, gl::CLAMP_TO_EDGE as GLint);
            gl::TexParameteri(gl::TEXTURE_2D, gl::TEXTURE_MIN_FILTER, gl::LINEAR as GLint);
            gl::TexParameteri(gl::TEXTURE_2D, gl::TEXTURE_MAG_FILTER, gl::LINEAR as GLint);
            gl::TexImage2D(
                gl::TEXTURE_2D,
                0,
                gl::RGBA as GLint,
                tile.width as GLsizei,
                tile.height as GLsizei,
                0,
                gl::RGBA,
                gl::UNSIGNED_BYTE,
                if direct { rows.as_ptr().cast() } else { ptr::null() },
            );
        }

        if !direct {
            // Premultiply *before* filtering so invisible RGB cannot bleed into visible
            // edges. Pack strips of at most 1 MiB without requiring GLES3 UNPACK_ROW_LENGTH.
            let x = tile.x as usize * 4;
            let width = tile.width as usize;
            let strip_rows = ((1024 * 1024) / (width * 4)).min(tile.height as usize);
            for (i, strip) in rows.chunks(stride * strip_rows).enumerate() {
                scratch.clear();
                scratch.reserve(width * (strip.len() / stride));
                for row in strip.chunks_exact(stride) {
                    scratch.extend(row[x..x + width * 4].chunks_exact(4).map(premultiply));
                }
                unsafe {
                    gl::TexSubImage2D(
                        gl::TEXTURE_2D,
                        0,
                        0,
                        (i * strip_rows) as GLint,
                        width as GLsizei,
                        (strip.len() / stride) as GLsizei,
                        gl::RGBA,
                        gl::UNSIGNED_BYTE,
                        scratch.as_ptr().cast(),
                    );
                }
            }
        }
        Self { id, pixels: Arc::downgrade(pixels), used: true }
    }
}

fn premultiply(pixel: &[u8]) -> [u8; 4] {
    let alpha = pixel[3];
    let scale = |value: u8| ((u16::from(value) * u16::from(alpha) + 127) / 255) as u8;
    [scale(pixel[0]), scale(pixel[1]), scale(pixel[2]), alpha]
}

impl Drop for Texture {
    fn drop(&mut self) {
        unsafe { gl::DeleteTextures(1, &self.id) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cropped_tiles_share_edges_and_filtering_samples() {
        let quad = Quad {
            pixels: Arc::new(Pixels { width: 16, height: 4, rgba: vec![0; 16 * 4 * 4] }),
            dest: [3., 7., 100., 12.],
            uv: [0.625, 0.25, 0.3125, 0.5],
            id: 1,
            z: 0,
        };
        let mut parts = Vec::new();
        for_each_tile(&quad, 8, |tile, dest, uv| parts.push((tile, dest, uv)));
        // Source columns 10..15 cross the seam at 12. Both tiles include columns 11
        // and 12, while the fully clipped tile to the left does not get uploaded.
        assert_eq!(
            parts,
            [
                (
                    Tile { x: 5, y: 0, width: 8, height: 4 },
                    [3., 7., 43., 19.],
                    [5. / 8., 0.25, 7. / 8., 0.75]
                ),
                (
                    Tile { x: 11, y: 0, width: 5, height: 4 },
                    [43., 7., 103., 19.],
                    [0.2, 0.25, 0.8, 0.75]
                ),
            ]
        );
    }

    #[test]
    fn transparent_texels_cannot_tint_neighbors() {
        assert_eq!(premultiply(&[255, 0, 255, 0]), [0, 0, 0, 0]);
        assert_eq!(premultiply(&[255, 127, 1, 128]), [128, 64, 1, 128]);
    }
}
