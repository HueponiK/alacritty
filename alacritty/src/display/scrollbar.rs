//! Native Qt slider over the terminal grid. No Qt resources until there's scrollback.

use std::ffi::c_void;
use std::ptr::NonNull;
use std::slice;
use std::time::Duration;

use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::term::TermMode;
use winit::window::WindowId;

use super::SizeInfo;
use super::damage::FrameDamage;
use crate::config::scrolling::{Position, Scrollbar as Config, Visibility};
use crate::event::{Event, EventType};
use crate::renderer::Renderer;
use crate::scheduler::{Scheduler, TimerId, Topic};

unsafe extern "C" {
    fn scrollbar_new(width: *mut i32, minimum: *mut i32) -> *mut c_void;
    fn scrollbar_free(bar: *mut c_void);
    fn scrollbar_pixels(
        bar: *mut c_void,
        width: i32,
        height: i32,
        scale: f64,
        hover: bool,
        pressed: bool,
    ) -> *const u8;
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) struct Thumb {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    scale: f64,
    hover: bool,
    pressed: bool,
}

pub(crate) struct Slider {
    native: NonNull<c_void>,
    width: i32,
    minimum: i32,
    cached: Option<Thumb>,
}

impl Slider {
    fn new() -> Self {
        let (mut width, mut minimum) = (0, 0);
        let native = NonNull::new(unsafe { scrollbar_new(&mut width, &mut minimum) }).unwrap();
        Self { native, width, minimum, cached: None }
    }

    pub(crate) fn pixels(&mut self, thumb: Thumb, force: bool) -> Option<&[u8]> {
        // Translation alone doesn't alter the Qt image.
        let key = Thumb { x: 0, y: 0, ..thumb };
        if !force && self.cached == Some(key) {
            return None;
        }
        let pixels = unsafe {
            scrollbar_pixels(
                self.native.as_ptr(),
                thumb.width,
                thumb.height,
                thumb.scale,
                thumb.hover,
                thumb.pressed,
            )
        };
        if pixels.is_null() {
            return None;
        }
        self.cached = Some(key);
        // The Qt image is RGBA8888 with no row padding, valid until the next mutable borrow.
        Some(unsafe {
            slice::from_raw_parts(pixels, thumb.width as usize * thumb.height as usize * 4)
        })
    }
}

impl Drop for Slider {
    fn drop(&mut self) {
        unsafe { scrollbar_free(self.native.as_ptr()) };
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Track {
    top: i32,
    travel: i32,
    height: i32,
    history: usize,
}

impl Track {
    fn new(size: &SizeInfo, history: usize, minimum: i32) -> Option<Self> {
        let top = size.grid_top() as i32;
        let lines = size.screen_lines();
        let available =
            (size.height() as i32 - top).min((size.cell_height() * lines as f32) as i32);
        if history == 0 || available <= minimum {
            return None;
        }
        let height = (available as f64 * lines as f64 / (history + lines) as f64).round() as i32;
        let height = height.clamp(minimum, available - 1);
        Some(Self { top, travel: available - height, height, history })
    }

    fn y(self, offset: usize) -> i32 {
        self.top + self.travel
            - (self.travel as f64 * offset as f64 / self.history as f64).round() as i32
    }

    pub(crate) fn drag(self, y: f64, grab: f64, offset: usize) -> Scroll {
        let fraction = ((y - grab - self.top as f64) / self.travel as f64).clamp(0., 1.);
        let target = ((1. - fraction) * self.history as f64).round() as i32;
        Scroll::Delta(target - offset as i32)
    }
}

#[derive(Default)]
pub(crate) struct Scrollbar {
    slider: Option<Slider>,
    pending_history: Option<usize>,
    painted: Option<Thumb>,
    recent: bool,
    pub hover: bool,
    pub grab: Option<f64>,
    // Keep swallowing the release even when a tab switch cancels the drag.
    pub captured: bool,
}

impl Scrollbar {
    // Loading the Plasma plugins on the first wheel event stalls that frame.
    // Wait for idle scrollback, or present the first scroll before loading Qt.
    pub(super) fn after_present(
        &mut self,
        scheduler: &mut Scheduler,
        id: WindowId,
        history: Option<usize>,
    ) {
        if self.slider.is_some() || (history.is_none() && self.pending_history.is_none()) {
            return;
        }
        let timer = TimerId::new(Topic::PrepareScrollbar, id);
        scheduler.unschedule(timer);
        self.pending_history = history;
        if history.is_some() {
            let delay = if self.recent { Duration::ZERO } else { Duration::from_millis(200) };
            scheduler.schedule(Event::new(EventType::PrepareScrollbar, id), delay, false, timer);
        }
    }

    pub(super) fn prepare(&mut self, renderer: &mut Renderer, size: &SizeInfo, scale: f64) -> bool {
        let Some(history) = self.pending_history.take() else { return false };
        if self.slider.is_some() {
            return false;
        }
        // Some drivers JIT the blend pipeline on first draw, not at program link.
        // Warm it on the unpresented back buffer. The next frame clears it before
        // rendering content, and uses the same texture at the new scroll offset.
        if let Some(track) = self.track(size, history, scale) {
            let slider = self.slider.as_mut().unwrap();
            let thumb = Thumb {
                x: 0,
                y: 0,
                width: (slider.width as f64 * scale * 0.55).ceil() as i32,
                height: track.height,
                scale,
                hover: false,
                pressed: false,
            };
            renderer.draw_scrollbar(size, thumb, slider);
            unsafe { crate::gl::Flush() };
        }
        self.recent
    }

    pub(crate) fn reset(&mut self) {
        self.pending_history = None;
        self.grab = None;
        self.recent = false;
        self.hover = false;
    }

    pub(crate) fn reveal(&mut self, scheduler: &mut Scheduler, id: WindowId) {
        self.recent = true;
        let timer = TimerId::new(Topic::HideScrollbar, id);
        scheduler.unschedule(timer);
        let event = Event::new(EventType::HideScrollbar, id);
        scheduler.schedule(event, Duration::from_millis(1000), false, timer);
    }

    pub(crate) fn hide(&mut self) -> bool {
        let visible = self.recent && !self.hover && !self.captured;
        self.recent = false;
        visible
    }

    pub(crate) fn enabled(config: Config, mode: TermMode, history: usize) -> bool {
        history != 0
            && config.visibility != Visibility::Never
            && !mode.intersects(TermMode::ALT_SCREEN | TermMode::MOUSE_MODE)
    }

    pub(crate) fn track(&mut self, size: &SizeInfo, history: usize, scale: f64) -> Option<Track> {
        let slider = self.slider.get_or_insert_with(Slider::new);
        let minimum = (scale * slider.minimum.max(2) as f64).ceil() as i32;
        Track::new(size, history, minimum)
    }

    pub(crate) fn hit(&self, config: Config, size: &SizeInfo, scale: f64, x: f64, y: f64) -> bool {
        let edge = match config.position {
            Position::Right => size.width() as f64 - x,
            Position::Left => x,
        };
        let top = size.grid_top() as f64;
        let bottom = top + size.screen_lines() as f64 * size.cell_height() as f64;
        let width = if self.hover || self.captured {
            scale * self.slider.as_ref().map_or(5, |s| s.width) as f64
        } else if let Some(thumb) = self.painted {
            // The collapsed handle can extend beyond the edge activation zone.
            thumb.width as f64
        } else {
            scale * 5.
        };
        edge >= 0. && edge <= width && y >= top && y < bottom
    }

    pub(crate) fn press(&mut self, track: Track, offset: usize, y: f64) -> Option<Scroll> {
        self.captured = true;
        let grab = y - track.y(offset) as f64;
        if grab < 0. {
            Some(Scroll::PageUp)
        } else if grab >= track.height as f64 {
            Some(Scroll::PageDown)
        } else {
            self.grab = Some(grab);
            None
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn draw(
        &mut self,
        renderer: &mut Renderer,
        damage: &mut FrameDamage,
        size: &SizeInfo,
        scale: f64,
        config: Config,
        history: usize,
        offset: usize,
        mode: TermMode,
    ) {
        let enabled = Self::enabled(config, mode, history);
        if !enabled {
            self.reset();
        }
        let visible = self.hover
            || self.grab.is_some()
            || (self.recent && self.slider.is_some())
            || (enabled && config.visibility == Visibility::Always);
        let mut current = None;
        let track = if visible { self.track(size, history, scale) } else { None };
        if let Some(track) = track {
            let slider = self.slider.as_mut().unwrap();
            let expanded = self.hover || self.grab.is_some();
            let width =
                (slider.width as f64 * scale * if expanded { 1. } else { 0.55 }).ceil() as i32;
            let x = match config.position {
                Position::Right => size.width() as i32 - width,
                Position::Left => 0,
            };
            let thumb = Thumb {
                x,
                y: track.y(offset),
                width,
                height: track.height,
                scale,
                hover: expanded,
                pressed: self.grab.is_some(),
            };
            renderer.draw_scrollbar(size, thumb, slider);
            current = Some(thumb);
        }
        if current != self.painted {
            for rect in [self.painted, current].into_iter().flatten() {
                damage.add_viewport_rect(size, rect.x, rect.y, rect.width, rect.height);
            }
            self.painted = current;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drag_covers_large_history_below_tabs() {
        let mut size = SizeInfo::new(800., 400., 10., 20., 0., 0., false);
        size.tab_height = 30.;
        size.height += size.tab_height;
        let track = Track::new(&size, 100_000, 24).unwrap();
        assert_eq!(track.y(100_000), 30);
        assert_eq!(track.y(0) + track.height, 430);
        let mut bar = Scrollbar::default();
        assert!(bar.press(track, 0, 420.).is_none());
        let grab = bar.grab.unwrap();
        assert!(matches!(track.drag(-10., grab, 100), Scroll::Delta(99900)));
        assert!(matches!(track.drag(500., grab, 100), Scroll::Delta(-100)));
        assert!(matches!(track.drag(232., grab, 0), Scroll::Delta(50000)));
    }

    #[test]
    fn track_clicks_and_unscrollable_grids() {
        let size = SizeInfo::new(800., 400., 10., 20., 0., 0., false);
        let track = Track::new(&size, 20, 24).unwrap();
        let mut bar = Scrollbar::default();
        assert!(matches!(bar.press(track, 0, 100.), Some(Scroll::PageUp)));
        assert!(matches!(bar.press(track, 20, 300.), Some(Scroll::PageDown)));
        assert!(Track::new(&size, 0, 24).is_none());
        assert!(Track::new(&size, 20, 400).is_none());
    }
}
