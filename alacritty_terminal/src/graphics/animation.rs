//! Kitty animation frames. Each frame owns a complete canvas, so editing or removing its
//! base never changes an already composed frame. The renderer observes immutable snapshots.

use std::sync::Arc;
use std::time::{Duration, Instant};

use super::{Command, Pixels, Result, TOO_LARGE};

// Bound metadata and the work of skipping gapless frames even for one-pixel animations.
const MAX_FRAMES: usize = 4096;
const MISSING_FRAME: &str = "ENOENT:unknown animation frame";
const OUT_OF_BOUNDS: &str = "EINVAL:frame rectangle out of bounds";

#[derive(Debug)]
struct Frame {
    pixels: Arc<Pixels>,
    gap_ms: u32,
}

#[derive(Debug, PartialEq, Eq)]
enum State {
    Stopped,
    Loading,
    Running,
}

#[derive(Debug)]
pub(super) struct Animation {
    frames: Vec<Frame>,
    current: usize,
    state: State,
    since: Option<Instant>,
    cycle_ms: u64,
    loops: u32,
    completed: u32,
}

impl Animation {
    pub(super) fn new(pixels: Pixels) -> Self {
        Self {
            frames: vec![Frame { pixels: Arc::new(pixels), gap_ms: 0 }],
            current: 0,
            state: State::Stopped,
            since: None,
            cycle_ms: 0,
            loops: 0,
            completed: 0,
        }
    }

    pub(super) fn len(&self) -> usize {
        self.frames.len()
    }

    pub(super) fn bytes(&self) -> usize {
        self.len() * self.current().rgba.len()
    }

    pub(super) fn current(&self) -> &Arc<Pixels> {
        &self.frames[self.current].pixels
    }

    pub(super) fn update(
        &mut self,
        cmd: &Command,
        data: Option<Pixels>,
        available: usize,
    ) -> Result<()> {
        match cmd.action() {
            b'f' => self.load(cmd, data.ok_or("EINVAL:missing frame data")?, available),
            b'c' => self.compose(cmd),
            b'a' => self.control(cmd),
            b'd' => {
                // Deleting the sole remaining frame is handled at the image level.
                let index = (cmd.get(b'r') as usize).clamp(1, self.len()) - 1;
                self.cycle_ms -= u64::from(self.frames.remove(index).gap_ms);
                if self.current > index {
                    self.current -= 1;
                } else if self.current == index {
                    self.current = index.min(self.len() - 1);
                    self.since = None;
                }
                Ok(())
            },
            _ => Err("EINVAL:invalid animation action"),
        }
    }

    fn set_gap(&mut self, index: usize, gap: i32) {
        if gap != 0 {
            let frame = &mut self.frames[index];
            self.cycle_ms -= u64::from(frame.gap_ms);
            frame.gap_ms = gap.max(0) as u32;
            self.cycle_ms += u64::from(frame.gap_ms);
        }
    }

    fn load(&mut self, cmd: &Command, data: Pixels, available: usize) -> Result<()> {
        if matches!(cmd.get(b'f'), 8 | 16) {
            return Err("EINVAL:indexed images cannot be animated");
        }
        let canvas = self.current();
        let dest = [cmd.get(b'x'), cmd.get(b'y')];
        let size = [data.width, data.height];
        check_rect(canvas, dest, size)?;
        let full = size == [canvas.width, canvas.height];
        let replace = cmd.get(b'X') == 1;
        let gap = cmd.get(b'z') as i32;
        let number = cmd.get(b'r') as usize;
        if (1..=self.len()).contains(&number) {
            let pixels = &mut self.frames[number - 1].pixels;
            if full && replace {
                *pixels = Arc::new(data);
            } else {
                blit(Some(&data), Arc::make_mut(pixels), [0, 0], dest, size, replace);
            }
            self.set_gap(number - 1, gap);
            return Ok(());
        }

        // Kitty appends for r=0 and for frame numbers past the last frame.
        if self.len() >= MAX_FRAMES || canvas.rgba.len() > available {
            return Err(TOO_LARGE);
        }
        let base = cmd.get(b'c') as usize;
        if base > self.len() {
            return Err(MISSING_FRAME);
        }
        let color = cmd.get(b'Y');
        let pixels = if full && (replace || (base == 0 && color == 0)) {
            data
        } else {
            let mut pixels = if base != 0 {
                self.frames[base - 1].pixels.as_ref().clone()
            } else {
                let rgba = if color == 0 {
                    vec![0; canvas.rgba.len()]
                } else {
                    color.to_be_bytes().repeat(canvas.rgba.len() / 4)
                };
                Pixels { width: canvas.width, height: canvas.height, rgba }
            };
            blit(Some(&data), &mut pixels, [0, 0], dest, size, replace);
            pixels
        };
        let gap_ms = if gap == 0 { 40 } else { gap.max(0) as u32 };
        self.cycle_ms += u64::from(gap_ms);
        self.frames.push(Frame { pixels: Arc::new(pixels), gap_ms });
        Ok(())
    }

    fn compose(&mut self, cmd: &Command) -> Result<()> {
        let source = cmd.get(b'r') as usize;
        let target = cmd.get(b'c') as usize;
        if !(1..=self.len()).contains(&source) || !(1..=self.len()).contains(&target) {
            return Err(MISSING_FRAME);
        }
        let canvas = self.current();
        let from = [cmd.get(b'X'), cmd.get(b'Y')];
        let to = [cmd.get(b'x'), cmd.get(b'y')];
        let mut size = [cmd.get(b'w'), cmd.get(b'h')];
        if size[0] == 0 {
            size[0] = canvas.width;
        }
        if size[1] == 0 {
            size[1] = canvas.height;
        }
        check_rect(canvas, from, size)?;
        check_rect(canvas, to, size)?;
        if source == target
            && from[0].abs_diff(to[0]) < size[0]
            && from[1].abs_diff(to[1]) < size[1]
        {
            return Err("EINVAL:overlapping frame rectangles");
        }

        let replace = cmd.get(b'C') == 1;
        if replace && size == [canvas.width, canvas.height] {
            self.frames[target - 1].pixels = Arc::clone(&self.frames[source - 1].pixels);
        } else {
            let src = (source != target).then(|| Arc::clone(&self.frames[source - 1].pixels));
            let dst = Arc::make_mut(&mut self.frames[target - 1].pixels);
            blit(src.as_deref(), dst, from, to, size, replace);
        }
        Ok(())
    }

    fn control(&mut self, cmd: &Command) -> Result<()> {
        let frame = cmd.get(b'r') as usize;
        let current = cmd.get(b'c') as usize;
        if frame > self.len() || current > self.len() {
            return Err(MISSING_FRAME);
        }
        let state = match cmd.get(b's') {
            0 => None,
            1 => Some(State::Stopped),
            2 => Some(State::Loading),
            3 => Some(State::Running),
            _ => return Err("EINVAL:invalid animation state"),
        };
        if frame != 0 {
            self.set_gap(frame - 1, cmd.get(b'z') as i32);
        }
        if current != 0 && current - 1 != self.current {
            self.current = current - 1;
            self.since = None;
        }
        if let Some(state) = state {
            if state == State::Stopped || self.state == State::Stopped {
                self.since = None;
            }
            self.state = state;
            self.completed = 0;
        }
        if let Some(loops) = cmd.get(b'v').checked_sub(1) {
            self.loops = loops;
        }
        Ok(())
    }

    /// Start timing at the first visible snapshot. Carry fractional frame time forward, so
    /// neither redraw latency nor multiple placements of the same image skew playback.
    pub(super) fn advance(&mut self, now: Instant) -> Option<Duration> {
        if self.state == State::Stopped || self.cycle_ms == 0 {
            return None;
        }
        let mut elapsed = now.saturating_duration_since(*self.since.get_or_insert(now));
        loop {
            let gap_ms = u64::from(self.frames[self.current].gap_ms);
            if gap_ms == self.cycle_ms {
                // No other frame is displayable.
                return None;
            }
            let gap = Duration::from_millis(gap_ms);
            if self.state == State::Loading {
                // There is no timer while waiting for more data. When frames arrive after a
                // stall, show the first new one instead of charging it for the stall.
                let next = self.frames[self.current + 1..].iter().position(|f| f.gap_ms != 0)?;
                if elapsed < gap {
                    return Some(gap - elapsed);
                }
                self.current += next + 1;
                elapsed = Duration::ZERO;
            } else if elapsed < gap {
                return Some(gap - elapsed);
            } else {
                elapsed -= gap;
                self.current += 1;
                if self.current == self.len() {
                    // A hidden animation can miss arbitrarily many cycles. Skip them in one
                    // step. MAX_FRAMES * i32::MAX milliseconds fits in u64 nanoseconds.
                    let cycle = Duration::from_millis(self.cycle_ms).as_nanos();
                    let wraps = 1 + elapsed.as_nanos() / cycle;
                    if self.loops != 0 {
                        if wraps >= u128::from(self.loops.saturating_sub(self.completed)) {
                            self.current = self.frames.iter().rposition(|f| f.gap_ms != 0).unwrap();
                            self.state = State::Stopped;
                            self.since = None;
                            return None;
                        }
                        self.completed += wraps as u32;
                    }
                    elapsed = Duration::from_nanos((elapsed.as_nanos() % cycle) as u64);
                    self.current = 0;
                }
            }
            self.since = Some(now - elapsed);
        }
    }
}

fn check_rect(canvas: &Pixels, [x, y]: [u32; 2], [w, h]: [u32; 2]) -> Result<()> {
    if u64::from(x) + u64::from(w) > u64::from(canvas.width)
        || u64::from(y) + u64::from(h) > u64::from(canvas.height)
    {
        return Err(OUT_OF_BOUNDS);
    }
    Ok(())
}

/// A missing source means two disjoint rectangles on the same canvas.
fn blit(
    src: Option<&Pixels>,
    dst: &mut Pixels,
    [sx, sy]: [u32; 2],
    [dx, dy]: [u32; 2],
    [width, height]: [u32; 2],
    replace: bool,
) {
    let stride = src.map_or(dst.width, |p| p.width);
    let len = width as usize * 4;
    for row in 0..height {
        let s = ((sy + row) * stride + sx) as usize * 4;
        let d = ((dy + row) * dst.width + dx) as usize * 4;
        let (source, target): (&[u8], &mut [u8]) = if let Some(src) = src {
            (&src.rgba[s..s + len], &mut dst.rgba[d..d + len])
        } else {
            let (before, after) = dst.rgba.split_at_mut(s.max(d));
            let first = &mut before[s.min(d)..][..len];
            let second = &mut after[..len];
            if s < d { (first, second) } else { (second, first) }
        };
        if replace {
            target.copy_from_slice(source);
            continue;
        }
        for (over, under) in source.chunks_exact(4).zip(target.chunks_exact_mut(4)) {
            let alpha = u32::from(over[3]);
            if alpha == 0 {
                continue;
            }
            if alpha == 255 || under[3] == 0 {
                under.copy_from_slice(over);
                continue;
            }
            // Source over in straight RGBA. Keep the combined alpha at full precision
            // until after unpremultiplying each color channel.
            let a = alpha * 255;
            let b = (255 - alpha) * u32::from(under[3]);
            let total = a + b;
            for channel in 0..3 {
                let value = a * u32::from(over[channel]) + b * u32::from(under[channel]);
                under[channel] = ((value + total / 2) / total) as u8;
            }
            under[3] = ((total + 127) / 255) as u8;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(colors: &[u32]) -> Pixels {
        Pixels {
            width: colors.len() as u32,
            height: 1,
            rgba: colors.iter().flat_map(|color| color.to_be_bytes()).collect(),
        }
    }

    fn cmd(header: &[u8]) -> Command {
        Command::parse(header).unwrap()
    }

    #[test]
    fn partial_frames_use_canvas_quota_and_preserve_snapshots() {
        let mut anim = Animation::new(row(&[0x0000ff80, 0x112233ff]));
        let load = cmd(b"a=f,c=1");
        let patch = row(&[0xff000080]);
        assert_eq!(anim.update(&load, Some(patch.clone()), 7), Err(TOO_LARGE));
        anim.update(&load, Some(patch), 8).unwrap();
        assert_eq!(anim.bytes(), 16);

        anim.update(&cmd(b"a=a,c=2"), None, 0).unwrap();
        let snapshot = Arc::clone(anim.current());
        assert_eq!(snapshot.rgba, row(&[0xaa0055c0, 0x112233ff]).rgba);
        anim.update(&cmd(b"a=f,r=2,x=1,X=1"), Some(row(&[0])), 0).unwrap();
        assert_eq!(anim.current().rgba, row(&[0xaa0055c0, 0]).rgba);
        assert_eq!(snapshot.rgba, row(&[0xaa0055c0, 0x112233ff]).rgba);

        let edited = Arc::clone(anim.current());
        anim.update(&cmd(b"a=d,d=f,r=1"), None, 0).unwrap();
        assert!(Arc::ptr_eq(&edited, anim.current()));
        assert_eq!(anim.bytes(), 8);
    }

    #[test]
    fn compose_copies_disjoint_regions_and_rejects_invalid_rectangles_atomically() {
        let mut anim = Animation::new(row(&[0x112233ff, 0xff000080, 0, 0]));
        anim.update(&cmd(b"a=c,r=1,c=1,w=2,x=2,C=1"), None, 0).unwrap();
        anim.update(&cmd(b"a=c,r=1,c=1,w=1,X=3"), None, 0).unwrap();
        let snapshot = Arc::clone(anim.current());
        assert_eq!(snapshot.rgba, row(&[0x881119ff, 0xff000080, 0x112233ff, 0xff000080]).rgba);

        for header in ["a=c,r=1,c=1,w=2,x=1", "a=c,r=1,c=1,w=1,X=4294967295", "a=c,r=1,c=1,w=1,y=1"]
        {
            let err = anim.update(&cmd(header.as_bytes()), None, 0).unwrap_err();
            assert!(err.starts_with("EINVAL:"));
        }
        assert_eq!(anim.update(&cmd(b"a=c,r=2,c=1"), None, 0), Err(MISSING_FRAME));
        assert!(Arc::ptr_eq(&snapshot, anim.current()));
    }

    #[test]
    fn background_and_cross_frame_composition_respect_offsets() {
        let mut anim = Animation::new(Pixels { width: 2, height: 2, rgba: vec![0; 16] });
        anim.update(&cmd(b"a=f,Y=4278190335,x=1"), Some(row(&[0xffffffff])), 16).unwrap();
        anim.update(&cmd(b"a=c,r=2,c=1,w=2,h=1,y=1"), None, 0).unwrap();
        assert_eq!(anim.current().rgba, row(&[0, 0, 0xff0000ff, 0xffffffff]).rgba);
        anim.update(&cmd(b"a=d,d=F,r=2"), None, 0).unwrap();
        assert_eq!(anim.current().rgba, row(&[0, 0, 0xff0000ff, 0xffffffff]).rgba);
    }

    #[test]
    fn finite_playback_skips_gapless_frames_and_preserves_deadlines() {
        let mut anim = Animation::new(row(&[0x111111ff]));
        anim.update(&cmd(b"a=f,z=-1"), Some(row(&[0])), 4).unwrap();
        anim.update(&cmd(b"a=f,z=20"), Some(row(&[0x333333ff])), 4).unwrap();
        anim.update(&cmd(b"a=f,z=-1"), Some(row(&[0])), 4).unwrap();
        anim.update(&cmd(b"a=a,s=3,r=1,z=10,v=3"), None, 0).unwrap();

        let start = Instant::now();
        let ms = Duration::from_millis;
        assert_eq!(anim.advance(start), Some(ms(10)));
        assert_eq!(anim.advance(start + ms(13)), Some(ms(17)));
        assert_eq!(anim.current().rgba, row(&[0x333333ff]).rgba);
        assert_eq!(anim.advance(start + ms(31)), Some(ms(9)));
        assert_eq!(anim.current().rgba, row(&[0x111111ff]).rgba);
        assert_eq!(anim.advance(start + ms(60)), None);
        assert_eq!(anim.current().rgba, row(&[0x333333ff]).rgba);

        anim.update(&cmd(b"a=a,s=3,c=1,v=1"), None, 0).unwrap();
        assert_eq!(anim.advance(start + ms(60)), Some(ms(10)));
        assert_eq!(anim.advance(start + ms(30_000_077)), Some(ms(13)));
        anim.update(&cmd(b"a=a,s=1,c=2"), None, 0).unwrap();
        assert_eq!(anim.advance(start + ms(30_000_100)), None);
        assert_eq!(anim.current().rgba, row(&[0]).rgba);
    }

    #[test]
    fn loading_waits_without_polling_or_skipping_new_frames() {
        let mut anim = Animation::new(row(&[0]));
        anim.update(&cmd(b"a=f,z=-1"), Some(row(&[0])), 4).unwrap();
        anim.update(&cmd(b"a=a,s=2"), None, 0).unwrap();
        let start = Instant::now();
        assert_eq!(anim.advance(start), None);
        anim.update(&cmd(b"a=f"), Some(row(&[0x111111ff])), 4).unwrap();
        assert_eq!(anim.advance(start), None);
        assert_eq!(anim.current().rgba, row(&[0x111111ff]).rgba);
        anim.update(&cmd(b"a=f"), Some(row(&[0x222222ff])), 4).unwrap();
        anim.update(&cmd(b"a=f"), Some(row(&[0x333333ff])), 4).unwrap();
        let later = start + Duration::from_secs(90);
        assert_eq!(anim.advance(later), Some(Duration::from_millis(40)));
        assert_eq!(anim.current().rgba, row(&[0x222222ff]).rgba);
        assert_eq!(anim.advance(later + Duration::from_millis(40)), None);
        assert_eq!(anim.current().rgba, row(&[0x333333ff]).rgba);
    }
}
