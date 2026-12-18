//! Kitty placements. Keep anchors in grid coordinates (including negative
//! history lines), separate from the pixel rectangle fitted inside the cells.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::{Range, RangeInclusive};
use std::sync::Arc;

use super::{Command, Pixels, Quad, Result};
use crate::grid::{Dimensions, Grid};
use crate::index::{Line, Point};
use crate::term::cell::Cell;

#[path = "placeholder.rs"]
mod placeholder;

const MAX_PLACEMENTS: usize = 16_384;
const MAX_DEPTH: usize = 32;

// Anonymous placements get an internal key above the u32 client namespace.
type Key = (u32, u64);
type Origins = BTreeMap<Key, [i64; 2]>;

fn image_keys(id: u32) -> RangeInclusive<Key> {
    (id, 0)..=(id, u64::MAX)
}

#[derive(Debug, Copy, Clone)]
enum Anchor {
    Grid([i64; 2]),
    Relative { parent: Key, offset: [i64; 2] },
    Virtual,
}

#[derive(Debug)]
struct Bounds {
    x: Range<i64>,
    y: Range<i64>,
}

#[derive(Debug)]
struct Placement {
    anchor: Anchor,
    z: i32,
    source: [u32; 2],
    uv: [f64; 4],
    offset: [u32; 2],
    requested: [u32; 2],
    cells: [u32; 2],
    rect: [f64; 4],
    // Permanent scroll clipping, measured from the original top edge. Do
    // not rescale the remaining source onto the smaller rectangle.
    clip: Range<i64>,
}

impl Placement {
    fn new(cmd: &Command, image: [u32; 2], cell: [u32; 2], anchor: Anchor) -> Result<Self> {
        let start = [cmd.get(b'x'), cmd.get(b'y')];
        let mut source = [cmd.get(b'w'), cmd.get(b'h')];
        let offset = [cmd.get(b'X'), cmd.get(b'Y')];
        let mut uv = [0.; 4];
        for axis in 0..2 {
            if offset[axis] >= cell[axis] {
                return Err("EINVAL:Offset outside cell");
            }
            let available = image[axis].saturating_sub(start[axis]);
            if available == 0 {
                return Err("EINVAL:Empty source rectangle");
            }
            if source[axis] == 0 || source[axis] > available {
                source[axis] = available;
            }
            uv[axis] = f64::from(start[axis]) / f64::from(image[axis]);
            uv[axis + 2] = f64::from(source[axis]) / f64::from(image[axis]);
        }
        let mut placement = Self {
            anchor,
            z: cmd.get(b'z') as i32,
            source,
            uv,
            offset,
            requested: [cmd.get(b'c'), cmd.get(b'r')],
            cells: [0; 2],
            rect: [0.; 4],
            clip: 0..i64::MAX,
        };
        placement.layout(cell);
        Ok(placement)
    }

    fn layout(&mut self, cell: [u32; 2]) {
        // Multiply before dividing: rounding the scale first can turn an
        // exact fit into an extra row/column when taking the ceiling below.
        let [width, height] = self.source.map(f64::from);
        let [cols, rows] = self.requested;
        let [cw, ch] = cell.map(f64::from);
        let x = f64::from(self.offset[0].min(cell[0].saturating_sub(1)));
        let y = f64::from(self.offset[1].min(cell[1].saturating_sub(1)));
        let w = f64::from(cols) * cw - x;
        let h = f64::from(rows) * ch - y;
        let [sw, sh] = match (cols, rows) {
            (0, 0) => [width, height],
            (0, _) => [width * h / height, h],
            (_, 0) => [w, height * w / width],
            // Kitty maps direct placements to the exact cell edges. Fitting each
            // cropped strip independently would leave gaps or shift adjacent rows.
            _ if !matches!(self.anchor, Anchor::Virtual) => [w, h],
            _ if w * height <= h * width => [w, height * w / width],
            _ => [width * h / height, h],
        };
        self.rect = [x, y, sw, sh];
        for (axis, available) in [w, h].into_iter().enumerate() {
            let size = self.rect[axis + 2];
            self.cells[axis] = if self.requested[axis] == 0 {
                ((size + self.rect[axis]) / f64::from(cell[axis])).ceil() as u32
            } else {
                self.rect[axis] += (available - size) / 2.;
                self.requested[axis]
            };
        }
    }

    fn bounds(&self, [x, y]: [i64; 2]) -> Bounds {
        Bounds {
            x: x..x + i64::from(self.cells[0]),
            y: y + self.clip.start..y + self.clip.end.min(i64::from(self.cells[1])),
        }
    }

    fn shift(&mut self, delta: i32, limits: Range<i64>) -> bool {
        let Anchor::Grid([_, y]) = &mut self.anchor else { return true };
        *y += i64::from(delta);
        self.clip.start = self.clip.start.max(limits.start - *y);
        if *y + i64::from(self.cells[1]) > limits.end {
            self.clip.end = self.clip.end.min(limits.end - *y);
        }
        self.clip.start < self.clip.end.min(i64::from(self.cells[1]))
    }
}

#[derive(Debug, Default)]
pub(super) struct Placements {
    // Clients can create and delete a named placement per cell. Index those
    // operations by key, without walking the rest of the image's placements.
    entries: BTreeMap<Key, Placement>,
    virtuals: BTreeSet<Key>,
    relatives: BTreeSet<Key>,
    anonymous: u64,
    orphans: Vec<u32>,
}

impl Placements {
    pub(super) fn contains(&self, id: u32) -> bool {
        self.entries.range(image_keys(id)).next().is_some()
    }

    pub(super) fn orphans(&mut self) -> impl Iterator<Item = u32> + '_ {
        self.orphans.drain(..).filter(|&id| self.entries.range(image_keys(id)).next().is_none())
    }

    fn ancestors(&self, mut anchor: Anchor) -> impl Iterator<Item = Key> + '_ {
        std::iter::from_fn(move || match anchor {
            Anchor::Relative { parent, .. } => {
                anchor = self.entries[&parent].anchor;
                Some(parent)
            },
            _ => None,
        })
    }

    fn anchor(&self, cmd: &Command, key: Key, cursor: Point) -> Result<Anchor> {
        let image = cmd.get(b'P');
        let placement = u64::from(cmd.get(b'Q'));
        if cmd.get(b'U') > 1 || cmd.get(b'C') > 1 || (placement != 0 && image == 0) {
            return Err("EINVAL:Invalid placement options");
        }
        if cmd.get(b'U') == 1 {
            return if image == 0 {
                Ok(Anchor::Virtual)
            } else {
                Err("EINVAL:Virtual placements cannot be relative")
            };
        }
        if image == 0 {
            return Ok(Anchor::Grid([cursor.column.0 as i64, i64::from(cursor.line.0)]));
        }

        // Resolve an omitted Q once so another put cannot silently reparent us.
        let missing = "ENOPARENT:No such parent placement";
        let parent = if placement == 0 {
            *self.entries.range(image_keys(image)).next_back().ok_or(missing)?.0
        } else {
            (image, placement)
        };
        if key == parent {
            return Err("ECYCLE:Placement references itself");
        }
        let entry = self.entries.get(&parent).ok_or(missing)?;
        let mut depth = 1;
        for ancestor in self.ancestors(entry.anchor) {
            if ancestor == key {
                return Err("ECYCLE:Placement references a descendant");
            }
            depth += 1;
        }
        // Reparenting an existing subtree must leave *all* its paths valid.
        if depth > MAX_DEPTH
            || (self.entries.contains_key(&key)
                && self.relatives.iter().any(|child| {
                    self.ancestors(self.entries[child].anchor)
                        .position(|ancestor| ancestor == key)
                        .is_some_and(|distance| depth + distance + 1 > MAX_DEPTH)
                }))
        {
            return Err("ETOODEEP:Relative placement chain too long");
        }
        let offset = [i64::from(cmd.get(b'H') as i32), i64::from(cmd.get(b'V') as i32)];
        Ok(Anchor::Relative { parent, offset })
    }

    pub(super) fn put(
        &mut self,
        cmd: &Command,
        id: u32,
        image: [u32; 2],
        cursor: Point,
        cell: [u32; 2],
    ) -> Result<[usize; 2]> {
        let anonymous = cmd.get(b'p') == 0
            || (cmd.action() == b'T' && cmd.get(b'i') == 0 && cmd.get(b'I') == 0);
        let key = if anonymous {
            self.anonymous += 1;
            (id, u64::from(u32::MAX) + self.anonymous)
        } else {
            (id, u64::from(cmd.get(b'p')))
        };
        if self.entries.len() >= MAX_PLACEMENTS && !self.entries.contains_key(&key) {
            return Err("ENOSPC:Too many placements");
        }
        let anchor = self.anchor(cmd, key, cursor)?;
        let placement = Placement::new(cmd, image, cell, anchor)?;
        let movement = if matches!(anchor, Anchor::Grid(_)) && cmd.get(b'C') == 0 {
            placement.cells.map(|n| n as usize)
        } else {
            [0, 0]
        };
        if self.entries.insert(key, placement).is_some() {
            self.virtuals.remove(&key);
            self.relatives.remove(&key);
        }
        match anchor {
            Anchor::Virtual => {
                self.virtuals.insert(key);
            },
            Anchor::Relative { .. } => {
                self.relatives.insert(key);
            },
            Anchor::Grid(_) => (),
        }
        Ok(movement)
    }

    /// All callers supply keys in tree order. Find descendants before removing
    /// any parents, including children matched directly by the same selector.
    fn discard(&mut self, keys: &[Key]) {
        if keys.is_empty() {
            return;
        }
        let mut children = Vec::new();
        for &key in &self.relatives {
            if self
                .ancestors(self.entries[&key].anchor)
                .any(|parent| keys.binary_search(&parent).is_ok())
            {
                children.push(key);
            }
        }
        for &key in keys {
            self.entries.remove(&key);
            self.virtuals.remove(&key);
            self.relatives.remove(&key);
        }
        for key in children {
            self.entries.remove(&key);
            self.relatives.remove(&key);
            self.orphans.push(key.0);
        }
        self.orphans.dedup();
    }

    pub(super) fn remove(&mut self, id: u32) {
        let keys: Vec<_> = self.entries.range(image_keys(id)).map(|(&key, _)| key).collect();
        self.discard(&keys);
    }

    pub(super) fn delete(
        &mut self,
        cmd: &Command,
        id: u32,
        cursor: Point,
        grid: &Grid<Cell>,
    ) -> Result<Vec<u32>> {
        let mode = (cmd.get(b'd') as u8).to_ascii_lowercase();
        let (x, y) = (cmd.get(b'x'), cmd.get(b'y'));
        let z = cmd.get(b'z') as i32;
        let mut keys = Vec::new();
        match mode {
            b'i' | b'n' => {
                let p = cmd.get(b'p');
                if p == 0 {
                    self.remove(id);
                } else {
                    let key = (id, u64::from(p));
                    if !self.entries.contains_key(&key) {
                        return Ok(Vec::new());
                    }
                    self.discard(&[key]);
                }
                return Ok(vec![id]);
            },
            b'r' if x <= y => {
                keys.extend(self.entries.range((x, 0)..=(y, u64::MAX)).map(|(&key, _)| key))
            },
            0 | b'a' | b'c' | b'p' | b'q' | b'x' | b'y' | b'z' => {
                let positions = if mode != b'z' && !self.relatives.is_empty() {
                    self.placeholders(grid, |_, _, _, _| {})
                } else {
                    Origins::new()
                };
                let (x, y) = if mode == b'c' {
                    (cursor.column.0 as i64, i64::from(cursor.line.0))
                } else {
                    (i64::from(x) - 1, i64::from(y) - 1)
                };
                for (&key, entry) in &self.entries {
                    if matches!(entry.anchor, Anchor::Virtual) {
                        continue;
                    }
                    let matches = if mode == b'z' {
                        entry.z == z
                    } else {
                        let Some(origin) = self.origin(key, entry, &positions) else { continue };
                        let bounds = entry.bounds(origin);
                        match mode {
                            0 | b'a' => {
                                bounds.x.start < grid.columns() as i64
                                    && bounds.x.end > 0
                                    && bounds.y.start < grid.screen_lines() as i64
                                    && bounds.y.end > 0
                            },
                            b'x' => bounds.x.contains(&x),
                            b'y' => bounds.y.contains(&y),
                            _ => {
                                (mode != b'q' || entry.z == z)
                                    && bounds.x.contains(&x)
                                    && bounds.y.contains(&y)
                            },
                        }
                    };
                    if matches {
                        keys.push(key);
                    }
                }
            },
            _ => return Err("EINVAL:Invalid delete selector"),
        }
        self.discard(&keys);
        let mut ids: Vec<_> = keys.into_iter().map(|key| key.0).collect();
        ids.dedup();
        Ok(ids)
    }

    pub(super) fn scroll(&mut self, region: Range<Line>, delta: i32, history: usize, lines: usize) {
        let start = i64::from(region.start.0);
        let end = i64::from(region.end.0);
        let into_history = start == 0 && delta < 0;
        let full = start == 0 && end == lines as i64;
        let top = if into_history { -(history as i64) } else { start };
        // A freshly placed tall image may extend below the screen until the
        // cursor has scrolled enough rows to reveal it.
        let bottom = if full && delta < 0 { i64::MAX } else { end };
        let mut expired = Vec::new();
        for (&key, entry) in &mut self.entries {
            let Anchor::Grid(origin) = entry.anchor else { continue };
            let rows = entry.bounds(origin).y;
            if (!into_history && rows.start < start) || (!full && rows.end > end) {
                continue;
            }
            if !entry.shift(delta, top..bottom) {
                expired.push(key);
            }
        }
        self.discard(&expired);
    }

    pub(super) fn resize(&mut self, delta: i32, lines: usize, history: usize, cell: [u32; 2]) {
        let mut expired = Vec::new();
        for (&key, entry) in &mut self.entries {
            entry.layout(cell);
            if !entry.shift(delta, -(history as i64)..lines as i64) {
                expired.push(key);
            }
        }
        self.discard(&expired);
    }

    fn origin(&self, mut key: Key, entry: &Placement, positions: &Origins) -> Option<[i64; 2]> {
        let (mut dx, mut dy) = (0, 0);
        let mut anchor = entry.anchor;
        let [x, y] = loop {
            match anchor {
                Anchor::Grid(origin) => break origin,
                Anchor::Virtual => break *positions.get(&key)?,
                Anchor::Relative { parent, offset } => {
                    dx += offset[0];
                    dy += offset[1];
                    key = parent;
                    anchor = self.entries[&key].anchor;
                },
            }
        };
        Some([x + dx, y + dy])
    }

    /// Draw consecutive placeholder strips as one rectangle, and collect the
    /// minimum occupied x and y independently for virtual parents.
    fn placeholders(
        &self,
        grid: &Grid<Cell>,
        mut draw: impl FnMut(Key, &Placement, [i64; 2], Bounds),
    ) -> Origins {
        let mut positions = Origins::new();
        if self.virtuals.is_empty() {
            return positions;
        }
        let mut pending: Option<(Key, [i64; 2], Bounds)> = None;
        for run in placeholder::runs(grid) {
            let key = if run.placement == 0 {
                let Some(&key) = self.virtuals.range(image_keys(run.id)).next() else { continue };
                key
            } else {
                (run.id, u64::from(run.placement))
            };
            let Some(entry) = self.entries.get(&key) else { continue };
            if !matches!(entry.anchor, Anchor::Virtual)
                || run.row >= i64::from(entry.cells[1])
                || run.column >= i64::from(entry.cells[0])
            {
                continue;
            }
            if !self.relatives.is_empty() {
                let pos = positions.entry(key).or_insert([run.x, run.y]);
                pos[0] = pos[0].min(run.x);
                pos[1] = pos[1].min(run.y);
            }
            let origin = [run.x - run.column, run.y - run.row];
            let x = run.x..run.x + run.width;
            if let Some((previous, start, clip)) = &mut pending {
                if *previous == key && *start == origin && clip.x == x && clip.y.end == run.y {
                    clip.y.end += 1;
                    continue;
                }
            }
            let bounds = Bounds { x, y: run.y..run.y + 1 };
            if let Some((key, origin, clip)) = pending.replace((key, origin, bounds)) {
                draw(key, &self.entries[&key], origin, clip);
            }
        }
        if let Some((key, origin, clip)) = pending {
            draw(key, &self.entries[&key], origin, clip);
        }
        positions
    }

    pub(super) fn render(
        &self,
        grid: &Grid<Cell>,
        cell: [u32; 2],
        mut pixels: impl FnMut(u32) -> Option<Arc<Pixels>>,
        out: &mut Vec<Quad>,
    ) {
        let scroll = [0, grid.display_offset() as i64];
        let size = [grid.columns() as i64, grid.screen_lines() as i64];
        let mut draw = |key: Key, entry: &Placement, origin: [i64; 2], clip: Bounds| {
            let mut dest = [0.; 4];
            let mut uv = [0.; 4];
            for (axis, range) in [clip.x, clip.y].into_iter().enumerate() {
                let cell = f64::from(cell[axis]);
                let start = (origin[axis] + scroll[axis]) as f64 * cell + entry.rect[axis];
                let len = entry.rect[axis + 2];
                let left = start.max((range.start + scroll[axis]).max(0) as f64 * cell);
                let right =
                    (start + len).min((range.end + scroll[axis]).min(size[axis]) as f64 * cell);
                if right <= left {
                    return;
                }
                dest[axis] = left as f32;
                dest[axis + 2] = (right - left) as f32;
                uv[axis] = (entry.uv[axis] + entry.uv[axis + 2] * ((left - start) / len)) as f32;
                uv[axis + 2] = (entry.uv[axis + 2] * ((right - left) / len)) as f32;
            }
            if let Some(pixels) = pixels(key.0) {
                out.push(Quad { pixels, dest, uv, z: entry.z, id: key.0 });
            }
        };
        let positions = self.placeholders(grid, &mut draw);
        for (&key, entry) in &self.entries {
            if matches!(entry.anchor, Anchor::Virtual) {
                continue;
            }
            if let Some(origin) = self.origin(key, entry, &positions) {
                draw(key, entry, origin, entry.bounds(origin));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::grid::Scroll;
    use crate::index::Column;
    use crate::vte::ansi::{Color, Rgb};

    const CELL: [u32; 2] = [10, 10];

    fn cmd(header: &str) -> Command {
        Command::parse(header.as_bytes()).unwrap()
    }

    fn point(x: usize, y: i32) -> Point {
        Point::new(Line(y), Column(x))
    }

    fn quads(placements: &Placements, grid: &Grid<Cell>) -> Vec<Quad> {
        let mut out = Vec::new();
        let pixels = Arc::new(Pixels { width: 1, height: 1, rgba: vec![255; 4] });
        placements.render(grid, CELL, |_| Some(pixels.clone()), &mut out);
        out
    }

    #[test]
    fn crop_offset_and_viewport_clip() {
        let mut placements = Placements::default();
        let grid = Grid::new(4, 4, 0);
        let put = cmd("a=p,x=10,y=5,w=4294967295,h=10,X=2,c=3,r=3");
        assert_eq!(placements.put(&put, 7, [30, 20], point(2, 0), CELL), Ok([3, 3]));
        let quad = &quads(&placements, &grid)[0];
        assert_eq!(quad.dest, [22., 0., 18., 30.]);
        assert_eq!(quad.uv, [1. / 3., 0.25, 3. / 7., 0.5]);
        let put = cmd("a=p,r=5");
        assert_eq!(placements.put(&put, 8, [15, 3], point(0, 0), CELL), Ok([25, 5]));
    }

    #[test]
    fn uneven_source_strips_fill_adjacent_rows_without_horizontal_shift() {
        let mut placements = Placements::default();
        let grid = Grid::new(3, 100, 0);
        for (row, (y, h)) in [(0, 9), (9, 11), (20, 10)].into_iter().enumerate() {
            let put = cmd(&format!("a=p,y={y},h={h},c=100,r=1"));
            placements.put(&put, 1, [1000, 30], point(0, row as i32), CELL).unwrap();
        }
        let images = quads(&placements, &grid);
        assert_eq!(images[0].dest, [0., 0., 1000., 10.]);
        assert_eq!(images[1].dest, [0., 10., 1000., 10.]);
        assert_eq!(images[2].dest, [0., 20., 1000., 10.]);
        assert_eq!(images[1].uv, [0., 9. / 30., 1., 11. / 30.]);
    }

    #[test]
    fn virtual_placement_fits_whole_image_before_clipping_placeholder_rows() {
        let mut placements = Placements::default();
        let mut grid = Grid::<Cell>::new(2, 2, 0);
        let put = cmd("a=p,U=1,c=2,r=2");
        placements.put(&put, 42, [40, 20], point(0, 0), CELL).unwrap();
        for x in 0..2 {
            let cell = &mut grid[point(x, 0)];
            cell.c = '\u{10eeee}';
            cell.fg = Color::Indexed(42);
        }
        let quad = &quads(&placements, &grid)[0];
        assert_eq!(quad.dest, [0., 5., 20., 5.]);
        assert_eq!(quad.uv, [0., 0., 1., 0.5]);
    }

    #[test]
    fn scrolled_regions_clip_permanently_but_leave_straddling_images_in_place() {
        let mut placements = Placements::default();
        let grid = Grid::new(6, 6, 0);
        let put = cmd("a=p,C=1");
        assert_eq!(placements.put(&put, 1, [10, 30], point(0, 1), CELL), Ok([0, 0]));
        placements.put(&put, 2, [10, 30], point(1, 2), CELL).unwrap();
        placements.scroll(Line(2)..Line(6), -1, 0, 6);
        placements.scroll(Line(2)..Line(6), 1, 0, 6);
        let images = quads(&placements, &grid);
        assert_eq!(images[0].dest, [0., 10., 10., 30.]);
        assert_eq!(images[1].dest, [10., 30., 10., 20.]);
        assert_eq!(images[1].uv, [0., 1. / 3., 1., 2. / 3.]);
        placements.scroll(Line(2)..Line(6), 2, 0, 6);
        assert_eq!(quads(&placements, &grid)[1].uv, [0., 1. / 3., 1., 1. / 3.]);
    }

    #[test]
    fn history_and_screen_erase_use_different_origins() {
        let mut placements = Placements::default();
        let mut grid = Grid::new(4, 4, 2);
        let put = cmd("a=p,p=1");
        placements.put(&put, 1, CELL, point(1, 0), CELL).unwrap();
        placements.scroll(Line(0)..Line(4), -1, 1, 4);
        placements.put(&put, 2, CELL, point(0, 2), CELL).unwrap();
        placements.scroll(Line(0)..Line(4), -1, 2, 4);
        grid.scroll_up::<Color>(&(Line(0)..Line(4)), 2);
        grid.scroll_display(Scroll::Top);
        let deleted = placements.delete(&Command::default(), 0, point(0, 0), &grid).unwrap();
        assert_eq!(deleted, [2]);
        assert_eq!(quads(&placements, &grid)[0].dest, [10., 0., 10., 10.]);
        grid.scroll_display(Scroll::Bottom);
        placements.render(&grid, CELL, |_| panic!("decoded invisible image"), &mut Vec::new());
        placements.scroll(Line(0)..Line(4), -1, 2, 4);
        assert!(!placements.contains(1));
    }

    #[test]
    fn named_replacement_and_anonymous_placements_are_independent() {
        let mut placements = Placements::default();
        let grid = Grid::new(5, 5, 0);
        let named = cmd("a=p,p=1,z=-7");
        for x in 0..2 {
            placements.put(&named, 3, CELL, point(x, 0), CELL).unwrap();
            placements.put(&cmd("a=p"), 3, CELL, point(x, 0), CELL).unwrap();
        }
        let delete = cmd("a=d,d=q,x=2,y=1,z=-7");
        placements.delete(&delete, 0, point(0, 0), &grid).unwrap();
        let images = quads(&placements, &grid);
        assert_eq!(images.len(), 2);
        assert_eq!(images[0].dest, [0., 0., 10., 10.]);
        assert_eq!(images[1].dest, [10., 0., 10., 10.]);
    }

    #[test]
    fn moving_relative_tree_is_atomic_and_deletes_cascade() {
        let mut placements = Placements::default();
        let grid = Grid::new(6, 6, 0);
        let put = cmd("a=p,p=7");
        let child = cmd("a=p,p=8,P=1,Q=7,H=-1,V=2");
        let grandchild = cmd("a=p,p=9,P=2,Q=8,H=2");
        let here = point(0, 0);
        assert!(placements.put(&child, 2, CELL, here, CELL).unwrap_err().starts_with("ENOPARENT"));
        placements.put(&put, 1, CELL, here, CELL).unwrap();
        assert_eq!(placements.put(&child, 2, CELL, here, CELL), Ok([0, 0]));
        placements.put(&grandchild, 3, CELL, here, CELL).unwrap();
        placements.put(&put, 1, CELL, point(2, 1), CELL).unwrap();
        let cycle = cmd("a=p,p=7,P=3,Q=9");
        assert!(placements.put(&cycle, 1, CELL, here, CELL).unwrap_err().starts_with("ECYCLE"));
        assert_eq!(quads(&placements, &grid)[2].dest, [30., 30., 10., 10.]);
        placements.put(&put, 2, CELL, here, CELL).unwrap();
        placements.delete(&cmd("a=d,d=n,p=7"), 1, here, &grid).unwrap();
        assert_eq!(placements.orphans().collect::<Vec<_>>(), [3]);
        let remaining = quads(&placements, &grid);
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].id, 2);
    }

    #[test]
    fn virtual_runs_inherit_marks_merge_and_anchor_relative_children() {
        let mut placements = Placements::default();
        let mut grid = Grid::new(6, 6, 0);
        let id = (2 << 24) | 42;
        let put = cmd("a=p,p=5,U=1,c=3,r=2");
        let here = point(0, 0);
        assert_eq!(placements.put(&put, id, [30, 20], here, CELL), Ok([0, 0]));
        let relative = cmd("a=p,P=33554474,Q=5,V=2");
        placements.put(&relative, 2, CELL, here, CELL).unwrap();
        assert!(quads(&placements, &grid).is_empty());
        for (y, row) in ['\u{305}', '\u{30d}'].into_iter().enumerate() {
            for x in 0..3 {
                let cell = &mut grid[point(1 + x, 1 + y as i32)];
                cell.c = '\u{10eeee}';
                cell.fg = Color::Spec(Rgb { r: 0, g: 0, b: 42 });
                cell.set_underline_color(Some(Color::Indexed(5)));
                for &mark in &[row, '\u{305}', '\u{30e}'][..if x == 0 { 3 } else { 2 - x }] {
                    cell.push_zerowidth(mark);
                }
            }
        }
        let images = quads(&placements, &grid);
        assert_eq!(images.len(), 2);
        assert_eq!(images[0].dest, [10., 10., 30., 20.]);
        assert_eq!(images[1].dest, [10., 30., 10., 10.]);
        let deleted = placements.delete(&cmd("a=d,d=c"), 0, point(1, 3), &grid).unwrap();
        assert_eq!(deleted, [2]);
        placements.delete(&cmd("a=d,d=A"), 0, here, &grid).unwrap();
        assert_eq!(quads(&placements, &grid)[0].id, id);
        placements.delete(&cmd("a=d,d=r,x=33554474,y=33554474"), 0, here, &grid).unwrap();
        assert!(quads(&placements, &grid).is_empty());
    }

    #[test]
    fn resize_recomputes_hit_boxes_and_translates_only_root_anchors() {
        let mut placements = Placements::default();
        let grid = Grid::new(5, 10, 0);
        let here = point(0, 0);
        placements.put(&cmd("a=p,p=1,r=1"), 1, [30, 10], here, CELL).unwrap();
        placements.put(&cmd("a=p,P=1,Q=1,V=1"), 2, CELL, here, CELL).unwrap();
        placements.resize(2, 5, 0, [10, 20]);
        let cursor = cmd("a=d,d=c");
        assert_eq!(placements.delete(&cursor, 0, point(0, 3), &grid).unwrap(), [2]);
        assert_eq!(placements.delete(&cursor, 0, point(5, 2), &grid).unwrap(), [1]);
    }

    #[test]
    fn reparenting_cannot_push_existing_children_past_depth_limit() {
        let mut placements = Placements::default();
        let here = point(0, 0);
        let put = cmd("a=p,p=1");
        placements.put(&put, 1, CELL, here, CELL).unwrap();
        for image in 1..=MAX_DEPTH as u32 {
            let relative = cmd(&format!("a=p,p=1,P={image},Q=1"));
            placements.put(&relative, image + 1, CELL, here, CELL).unwrap();
        }
        placements.put(&put, 100, CELL, here, CELL).unwrap();
        let reparent = cmd("a=p,p=1,P=100,Q=1");
        assert!(
            placements.put(&reparent, 1, CELL, here, CELL).unwrap_err().starts_with("ETOODEEP")
        );
        placements.remove(1);
        assert_eq!(
            placements.orphans().collect::<Vec<_>>(),
            (2..=MAX_DEPTH as u32 + 1).collect::<Vec<_>>()
        );
    }

    #[test]
    fn non_bmp_column_and_omitted_placement_choose_a_virtual_prototype() {
        let mut placements = Placements::default();
        let mut grid = Grid::<Cell>::new(1, 4, 0);
        let here = point(0, 0);
        placements.put(&cmd("a=p,p=9,c=297,r=1,U=1"), 42, [297, 1], here, CELL).unwrap();
        let cell = &mut grid[here];
        cell.c = '\u{10eeee}';
        cell.fg = Color::Indexed(42);
        cell.push_zerowidth('\u{305}');
        cell.push_zerowidth('\u{1d244}');
        let quad = &quads(&placements, &grid)[0];
        assert_eq!(quad.dest, [0., 0., 10., 10.]);
        assert_eq!(quad.uv, [296. / 297., 0., 1. / 297., 1.]);
    }
}
