//! The shape of a display made to fit a viewer.

use crate::wire::VideoRequest;

/// The size, sharpness and refresh rate of a display made to fit a viewer
/// (see [`crate::wire::RemoteDisplayChoice`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MatchedDisplayShape {
    pub points_wide: usize,
    pub points_high: usize,
    /// Two pixels per point (Retina) rather than one.
    pub hi_dpi: bool,
    pub refresh_rate: usize,
}

impl MatchedDisplayShape {
    /// The most pixels a display made here is ever asked to hold.
    pub const MAX_PIXELS_WIDE: usize = 7680;
    pub const MAX_PIXELS_HIGH: usize = 4320;

    pub fn pixels_wide(&self) -> usize {
        self.points_wide * if self.hi_dpi { 2 } else { 1 }
    }

    pub fn pixels_high(&self) -> usize {
        self.points_high * if self.hi_dpi { 2 } else { 1 }
    }

    /// The display that fits a viewer, with the usual limits: see [`Self::fitting_within`].
    pub fn fitting(request: &VideoRequest) -> Option<Self> {
        Self::fitting_within(request, Self::MAX_PIXELS_WIDE, Self::MAX_PIXELS_HIGH, 1024, 640)
    }

    /// The display that fits a viewer: its window's size in points, its screen's sharpness and
    /// refresh rate. `None` if the viewer didn't say how many pixels make a point on its screen
    /// (an older viewer).
    ///
    /// `max_pixels_*` is the most pixels the display can hold. With `min_points_*` a small window
    /// still gets a desktop big enough to work on, in the window's shape; the stream is scaled
    /// down to fit, as it is for any display larger than the window.
    pub fn fitting_within(
        request: &VideoRequest,
        max_pixels_wide: usize,
        max_pixels_high: usize,
        min_points_wide: usize,
        min_points_high: usize,
    ) -> Option<Self> {
        let scale = (request.viewport_scale as usize).min(2);
        if scale < 1 || request.viewport_width < 64 || request.viewport_height < 64 {
            return None;
        }
        let s = scale as f64;
        let mut wide = request.viewport_width as f64 / s;
        let mut high = request.viewport_height as f64 / s;
        let grow = 1f64.max(min_points_wide as f64 / wide).max(min_points_high as f64 / high);
        let shrink = 1f64.min(max_pixels_wide as f64 / (wide * grow * s)).min(max_pixels_high as f64 / (high * grow * s));
        wide *= grow * shrink;
        high *= grow * shrink;
        // Whole points — and at one pixel per point an even number of them, because the stream's
        // sides are even: a display one pixel wider than its stream would be resampled, softening
        // every glyph.
        let step = if scale == 1 { 2.0 } else { 1.0 };
        let w = (((wide + 0.001) / step).floor() * step) as usize;
        let h = (((high + 0.001) / step).floor() * step) as usize;
        if w < 320 || h < 200 {
            return None;
        }
        // As fast as the viewer's screen, never slower than an ordinary monitor. (Written as a
        // clamp: rustc 1.93 miscompiles `if fps > 60 { fps.min(120) } else { 60 }` when optimising.)
        let refresh_rate = (request.max_fps as usize).clamp(60, 120);
        Some(Self { points_wide: w, points_high: h, hi_dpi: scale == 2, refresh_rate })
    }
}
