//! Kitty graphics protocol. Images are local to a screen; GL objects belong to the display.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::grid::{Dimensions, Grid};
use crate::term::cell::Cell;

mod animation;
mod command;
pub(crate) mod decode;
mod placements;
mod processor;
#[cfg(test)]
mod tests;

use animation::Animation;
use command::{Command, Upload};
use placements::Placements;
pub use processor::Processor;

type Result<T, E = &'static str> = std::result::Result<T, E>;
const MAX_BYTES: usize = 128 * 1024 * 1024;
const MAX_IMAGES: usize = 4096;
const MISSING: &str = "ENOENT:unknown image";
const TOO_LARGE: &str = "ENOSPC:image exceeds storage quota";

/// Immutable, top-to-bottom, non-premultiplied RGBA texture data.
#[derive(Debug, Clone)]
pub struct Pixels {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// A clipped placement in content pixels, with a normalized texture rectangle.
#[derive(Debug, Clone)]
pub struct Quad {
    pub pixels: Arc<Pixels>,
    pub dest: [f32; 4],
    pub uv: [f32; 4],
    pub z: i32,
    pub id: u32,
}

/// The palette is supplied lazily by the UI only when an indexed image is visible.
pub type Palette = [[u8; 3]; 256];

#[derive(Debug)]
enum Content {
    Direct(Animation),
    Indexed { source: Pixels, expanded: Option<Arc<Pixels>> },
}

impl Content {
    fn bytes(&self) -> usize {
        match self {
            // Charge a minimum per frame so many tiny images cannot bypass the quota
            // with frame metadata, Arc headers and allocator overhead.
            Self::Direct(frames) => frames.bytes().max(frames.len() * 256),
            Self::Indexed { source, .. } => {
                source.rgba.len() + source.width as usize * source.height as usize * 4
            },
        }
    }

    fn dimensions(&self) -> [u32; 2] {
        let pixels = match self {
            Self::Direct(frames) => frames.current().as_ref(),
            Self::Indexed { source, .. } => source,
        };
        [pixels.width, pixels.height]
    }
}

#[derive(Debug)]
struct Image {
    number: u32,
    serial: u64,
    content: Content,
}

#[derive(Debug, Default)]
pub(crate) struct Graphics {
    images: HashMap<u32, Image>,
    placements: Placements,
    bytes: usize,
    serial: u64,
    pending: Option<Upload>,
    // Coalesce full-screen line feeds until a placement is observed or modified.
    scroll_delta: i32,
    scroll_history: usize,
    scroll_lines: usize,
    palette: Option<Box<Palette>>,
}

impl Graphics {
    fn resolve(&self, cmd: &Command) -> Result<u32> {
        let id = cmd.get(b'i');
        let number = cmd.get(b'I');
        if id != 0 && number != 0 {
            return Err("EINVAL:both image id and number specified");
        }
        if id != 0 || cmd.action() == b'q' {
            return Ok(id);
        }
        if matches!(cmd.action(), b't' | b'T') {
            // Allocate from the high end to avoid colliding with common small client IDs.
            let mut next = u32::MAX - self.serial as u32;
            while next == 0 || self.images.contains_key(&next) {
                next = next.wrapping_sub(1);
            }
            return Ok(next);
        }
        if number == 0 {
            return Ok(0);
        }
        self.images
            .iter()
            .filter(|(_, image)| image.number == number)
            .max_by_key(|(_, image)| image.serial)
            .map(|(&id, _)| id)
            .ok_or(MISSING)
    }

    fn remove(&mut self, id: u32) {
        if let Some(image) = self.images.remove(&id) {
            self.bytes -= image.content.bytes();
            self.placements.remove(id);
            self.free_orphans();
        }
    }

    /// Relative placements and their last image reference die with their parent.
    fn free_orphans(&mut self) {
        for id in self.placements.orphans() {
            if let Some(image) = self.images.remove(&id) {
                self.bytes -= image.content.bytes();
            }
        }
    }

    pub(crate) fn trim(&mut self, limit: usize, max_images: usize) {
        self.flush_scroll();
        if self.bytes <= limit && self.images.len() <= max_images {
            return;
        }
        let mut oldest: Vec<_> = self
            .images
            .iter()
            .map(|(&id, image)| (self.placements.contains(id), image.serial, id))
            .collect();
        oldest.sort_unstable();
        for (_, _, id) in oldest {
            self.remove(id);
            if self.bytes <= limit && self.images.len() <= max_images {
                break;
            }
        }
    }

    fn apply(
        &mut self,
        cmd: &Command,
        id: u32,
        data: Option<Pixels>,
        grid: &Grid<Cell>,
        cell: [u32; 2],
        limit: usize,
    ) -> Result<[usize; 2]> {
        let cursor = grid.cursor.point;
        let action = cmd.action();
        let delete = cmd.get(b'd') as u8;
        match action {
            b'q' => {
                if id == 0 {
                    return Err("EINVAL:query needs an id");
                }
                if data.is_some_and(|pixels| pixels.rgba.len() > limit) {
                    return Err(TOO_LARGE);
                }
            },
            b't' | b'T' => {
                let pixels = data.ok_or("EINVAL:missing image data")?;
                let content = if matches!(cmd.get(b'f'), 8 | 16) {
                    Content::Indexed { source: pixels, expanded: None }
                } else {
                    Content::Direct(Animation::new(pixels))
                };
                let size = content.bytes();
                if size > limit {
                    return Err(TOO_LARGE);
                }
                self.remove(id);
                self.trim(limit - size, MAX_IMAGES - 1);
                self.serial += 1;
                self.images
                    .insert(id, Image { number: cmd.get(b'I'), serial: self.serial, content });
                self.bytes += size;
            },
            b'p' => (),
            b'd' if !delete.eq_ignore_ascii_case(&b'f') => {
                let ids = self.placements.delete(cmd, id, cursor, grid)?;
                self.free_orphans();
                if delete.is_ascii_uppercase() {
                    for affected in ids {
                        if !self.placements.contains(affected) {
                            self.remove(affected);
                        }
                    }
                    // An image uploaded without placing it has no placement to match.
                    if matches!(delete, b'I' | b'N')
                        && cmd.get(b'p') == 0
                        && !self.placements.contains(id)
                    {
                        self.remove(id);
                    } else if delete == b'R' {
                        let range = cmd.get(b'x')..=cmd.get(b'y');
                        self.images.retain(|id, image| {
                            if range.contains(id) && !self.placements.contains(*id) {
                                self.bytes -= image.content.bytes();
                                false
                            } else {
                                true
                            }
                        });
                    }
                }
            },
            b'f' | b'a' | b'c' | b'd' => {
                let available = limit.saturating_sub(self.bytes);
                let image = self.images.get_mut(&id).ok_or(MISSING)?;
                let before = image.content.bytes();
                let Content::Direct(frames) = &mut image.content else {
                    return Err("EINVAL:indexed images cannot be animated");
                };
                if action == b'd' && frames.len() == 1 {
                    if delete == b'F' {
                        self.remove(id);
                    }
                } else {
                    let available = if available < 256 { 0 } else { available };
                    frames.update(cmd, data, available)?;
                    self.bytes = self.bytes - before + image.content.bytes();
                }
            },
            _ => return Err("EINVAL:unknown action"),
        }
        if matches!(action, b'T' | b'p') {
            let image = self.images.get(&id).ok_or(MISSING)?;
            return self.placements.put(cmd, id, image.content.dimensions(), cursor, cell);
        }
        Ok([0, 0])
    }

    fn flush_scroll(&mut self) {
        if self.scroll_delta != 0 {
            let region = crate::index::Line(0)..crate::index::Line(self.scroll_lines as i32);
            self.placements.scroll(
                region,
                self.scroll_delta,
                self.scroll_history,
                self.scroll_lines,
            );
            self.scroll_delta = 0;
            self.free_orphans();
        }
    }

    pub(crate) fn scroll(
        &mut self,
        region: std::ops::Range<crate::index::Line>,
        delta: i32,
        grid: &Grid<Cell>,
    ) {
        // A single preview can have a placement per cell. Don't walk them all on every
        // newline of a build log. Only upward scrolling without margins is additive.
        let full = region.start.0 == 0 && region.end.0 == grid.screen_lines() as i32;
        if let (true, Some(total)) = (full && delta < 0, self.scroll_delta.checked_add(delta)) {
            self.scroll_delta = total;
            self.scroll_lines = grid.screen_lines();
            self.scroll_history = grid.history_size();
            return;
        }
        self.flush_scroll();
        self.placements.scroll(region, delta, grid.history_size(), grid.screen_lines());
        self.free_orphans();
    }

    pub(crate) fn clear(&mut self, grid: &Grid<Cell>) {
        self.flush_scroll();
        let _ = self.placements.delete(&Command::default(), 0, grid.cursor.point, grid);
        self.free_orphans();
        self.pending = None;
    }

    pub(crate) fn resize(&mut self, delta: i32, grid: &Grid<Cell>, cell: [u32; 2]) {
        self.flush_scroll();
        self.placements.resize(delta, grid.screen_lines(), grid.history_size(), cell);
        self.free_orphans();
    }

    pub(crate) fn render(
        &mut self,
        grid: &Grid<Cell>,
        cell: [u32; 2],
        now: Instant,
        palette: impl FnOnce() -> Palette,
        out: &mut Vec<Quad>,
    ) -> Option<Duration> {
        self.flush_scroll();
        let mut next = None;
        let mut palette = Some(palette);
        let mut colors = self.palette.take();
        self.placements.render(
            grid,
            cell,
            |id| {
                if matches!(self.images.get(&id)?.content, Content::Indexed { .. }) {
                    if let Some(build) = palette.take() {
                        let current = build();
                        if colors.as_deref() != Some(&current) {
                            for image in self.images.values_mut() {
                                if let Content::Indexed { expanded, .. } = &mut image.content {
                                    *expanded = None;
                                }
                            }
                            colors = Some(Box::new(current));
                        }
                    }
                }
                match &mut self.images.get_mut(&id)?.content {
                    Content::Direct(frames) => {
                        if frames.len() > 1 {
                            if let Some(delay) = frames.advance(now) {
                                next = Some(delay.min(next.unwrap_or(delay)));
                            }
                        }
                        Some(Arc::clone(frames.current()))
                    },
                    Content::Indexed { source, expanded } => {
                        let pixels = expanded.get_or_insert_with(|| {
                            Arc::new(decode::expand(source, colors.as_ref().unwrap()))
                        });
                        Some(Arc::clone(pixels))
                    },
                }
            },
            out,
        );
        self.palette = colors;
        out.sort_unstable_by_key(|q| (q.z, q.id));
        next
    }
}
