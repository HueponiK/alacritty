//! Offscreen Qt tab strip. Only the winit event thread owns or calls Qt.

use std::ffi::c_void;
use std::ptr::NonNull;
use std::slice;

unsafe extern "C" {
    fn tab_bar_new() -> *mut c_void;
    fn tab_bar_free(bar: *mut c_void);
    fn tab_bar_title(bar: *mut c_void, index: i32, text: *const u8, len: usize);
    fn tab_bar_update(bar: *mut c_void, count: i32, active: i32);
    fn tab_bar_resize(bar: *mut c_void, width: u32, scale: f64) -> u32;
    fn tab_bar_hover(bar: *mut c_void, x: f64, y: f64) -> bool;
    fn tab_bar_click(bar: *mut c_void, x: f64, y: f64, middle: bool, close: *mut bool) -> i32;
    fn tab_bar_pixels(bar: *mut c_void, render: bool) -> *const u8;
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Hit {
    Select(usize),
    Close(usize),
    New,
}

/// Owns the widgets and their last rendered image. NonNull keeps this !Send and !Sync.
pub(crate) struct TabBar {
    bar: NonNull<c_void>,
    width: u32,
    height: u32,
    scale: f64,
    dirty: bool,
}

impl TabBar {
    pub(crate) fn new() -> Self {
        let bar = NonNull::new(unsafe { tab_bar_new() }).expect("Failed to create Qt tab bar");
        Self { bar, width: 0, height: 0, scale: 1., dirty: true }
    }

    pub(crate) fn update<'a>(&mut self, titles: impl Iterator<Item = &'a str>, active: usize) {
        let mut count = 0;
        for title in titles {
            // Qt decodes the UTF-8 into its own QString before returning.
            unsafe { tab_bar_title(self.bar.as_ptr(), count, title.as_ptr(), title.len()) };
            count += 1;
        }
        unsafe { tab_bar_update(self.bar.as_ptr(), count, active as i32) };
        self.dirty = true;
    }

    pub(crate) fn resize(&mut self, width: u32, scale: f64) -> u32 {
        if self.width != width || self.scale != scale {
            self.width = width;
            self.scale = scale;
            self.height = unsafe { tab_bar_resize(self.bar.as_ptr(), width, scale) };
            self.dirty = true;
        }
        self.height
    }

    pub(crate) fn height(&self) -> u32 {
        self.height
    }

    pub(crate) fn hover(&mut self, pos: Option<(f64, f64)>) -> bool {
        let (x, y) = pos.unwrap_or((-1., -1.));
        let changed = unsafe { tab_bar_hover(self.bar.as_ptr(), x, y) };
        self.dirty |= changed;
        changed
    }

    pub(crate) fn click(&mut self, x: f64, y: f64, middle: bool) -> Option<Hit> {
        // Scroll buttons change the viewport without changing the active tab.
        self.dirty = true;
        let mut close = false;
        match unsafe { tab_bar_click(self.bar.as_ptr(), x, y, middle, &mut close) } {
            -2 => Some(Hit::New),
            -1 => None,
            index if close => Some(Hit::Close(index as usize)),
            index => Some(Hit::Select(index as usize)),
        }
    }

    /// Tightly packed, top-down RGBA8. A forced upload can reuse the cached QImage.
    pub(crate) fn pixels(&mut self, force: bool) -> Option<&[u8]> {
        if !self.dirty && !force {
            return None;
        }

        let pixels = unsafe { tab_bar_pixels(self.bar.as_ptr(), self.dirty) };
        if pixels.is_null() {
            return None;
        }
        self.dirty = false;

        // Format_RGBA8888 has no row padding. The native image is owned by the bar
        // and cannot be replaced or repainted until this exclusive borrow ends.
        let len = self.width as usize * self.height as usize * 4;
        Some(unsafe { slice::from_raw_parts(pixels, len) })
    }
}

impl Drop for TabBar {
    fn drop(&mut self) {
        unsafe { tab_bar_free(self.bar.as_ptr()) };
    }
}
