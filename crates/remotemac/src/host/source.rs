//! Where a host's picture comes from: this Mac's screen, or a picture made up for testing.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use remotemac_core::Clock;
use remotemac_macos::capture::{CaptureConfig, CaptureHandlers, Geometry, ScreenCapturer};
use remotemac_macos::{PixelBuffer, Rect};

/// What a session captures from.
pub(crate) trait FrameSource: Send + Sync {
    fn start(&self, config: CaptureConfig, display_id: Option<u32>) -> Result<Geometry, String>;
    fn update(&self, config: CaptureConfig, display_id: Option<u32>) -> Result<Geometry, String>;
    fn stop(&self);
    fn geometry(&self) -> Option<Geometry>;
    /// Whether it shows a display, so that one can be made to fit the viewer.
    fn shows_a_display(&self) -> bool;
}

impl FrameSource for ScreenCapturer {
    fn start(&self, config: CaptureConfig, display_id: Option<u32>) -> Result<Geometry, String> {
        ScreenCapturer::start(self, config, display_id)
    }

    fn update(&self, config: CaptureConfig, display_id: Option<u32>) -> Result<Geometry, String> {
        ScreenCapturer::update(self, config, display_id)
    }

    fn stop(&self) {
        ScreenCapturer::stop(self)
    }

    fn geometry(&self) -> Option<Geometry> {
        ScreenCapturer::geometry(self)
    }

    fn shows_a_display(&self) -> bool {
        true
    }
}

/// A moving picture that is nobody's screen: a bar sweeping across a coloured field, and the
/// frame's number in binary along the top, so that a viewer (or a test) can tell one frame from
/// the next. It "changes" on every frame, as a screen with a video playing does.
pub(crate) struct TestPattern {
    width: usize,
    height: usize,
    /// 0…1: which colour the field is, to tell several hosts apart at a glance.
    hue: f32,
    handlers: Arc<CaptureHandlers>,
    running: Mutex<Option<Running>>,
}

struct Running {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    geometry: Geometry,
    config: Arc<Mutex<CaptureConfig>>,
}

impl TestPattern {
    pub(crate) fn new(width: usize, height: usize, hue: f32, handlers: CaptureHandlers) -> Self {
        Self { width: width.max(64), height: height.max(64), hue, handlers: Arc::new(handlers), running: Mutex::new(None) }
    }

    /// The pattern scaled to fit within what was asked for (never enlarged), with even sides.
    fn stream_size(&self, config: &CaptureConfig) -> (usize, usize) {
        let scale = 1f64.min(config.max_width as f64 / self.width as f64).min(config.max_height as f64 / self.height as f64);
        let even = |v: f64| ((v as usize) & !1).max(2);
        (even(self.width as f64 * scale), even(self.height as f64 * scale))
    }

    fn geometry_for(&self, config: &CaptureConfig) -> Geometry {
        let (stream_width, stream_height) = self.stream_size(config);
        Geometry { display_id: 0, bounds: Rect::new(0.0, 0.0, self.width as f64 / 2.0, self.height as f64 / 2.0), stream_width, stream_height, refresh_rate: 60.0 }
    }
}

fn hue_to_bgr(hue: f32) -> [u8; 3] {
    let h = hue.rem_euclid(1.0) * 6.0;
    let x = 1.0 - (h % 2.0 - 1.0).abs();
    let (r, g, b) = match h as u32 {
        0 => (1.0, x, 0.0),
        1 => (x, 1.0, 0.0),
        2 => (0.0, 1.0, x),
        3 => (0.0, x, 1.0),
        4 => (x, 0.0, 1.0),
        _ => (1.0, 0.0, x),
    };
    let level = |v: f32| (40.0 + v * 110.0) as u8;
    [level(b), level(g), level(r)]
}

fn draw(buffer: &PixelBuffer, number: u64, field: [u8; 3]) {
    let (width, height) = (buffer.width(), buffer.height());
    buffer.fill(|bytes, bytes_per_row| {
        let bar = (number as usize * 6) % width;
        let bar_width = (width / 40).max(4);
        let cell = (width / 40).max(4);
        for y in 0..height {
            let row = &mut bytes[y * bytes_per_row..y * bytes_per_row + width * 4];
            for (x, pixel) in row.chunks_exact_mut(4).enumerate() {
                let in_bar = x >= bar && x < bar + bar_width;
                let colour = if y < cell && x < cell * 32 {
                    // The frame's number, most significant bit first: white for a one.
                    if (number >> (31 - x / cell)) & 1 == 1 { [255, 255, 255] } else { [0, 0, 0] }
                } else if in_bar {
                    [240, 240, 240]
                } else {
                    field
                };
                pixel[0] = colour[0];
                pixel[1] = colour[1];
                pixel[2] = colour[2];
                pixel[3] = 255;
            }
        }
    });
}

impl FrameSource for TestPattern {
    fn start(&self, config: CaptureConfig, _display_id: Option<u32>) -> Result<Geometry, String> {
        self.stop();
        let geometry = self.geometry_for(&config);
        let stop = Arc::new(AtomicBool::new(false));
        let shared_config = Arc::new(Mutex::new(config));
        let (handlers, stopping, current) = (self.handlers.clone(), stop.clone(), shared_config.clone());
        let (width, height, field) = (self.width, self.height, hue_to_bgr(self.hue));
        let thread = std::thread::Builder::new()
            .name("remotemac.host.pattern".into())
            .spawn(move || {
                let mut number = 0u64;
                let mut next = Clock::now();
                while !stopping.load(Ordering::Acquire) {
                    let config = *current.lock().unwrap();
                    let scale = 1f64.min(config.max_width as f64 / width as f64).min(config.max_height as f64 / height as f64);
                    let even = |v: f64| ((v as usize) & !1).max(2);
                    if let Some(buffer) = PixelBuffer::bgra(even(width as f64 * scale), even(height as f64 * scale)) {
                        draw(&buffer, number, field);
                        (handlers.on_frame)(buffer, Clock::now_micros());
                    }
                    number += 1;
                    next += 1.0 / config.fps.max(1) as f64;
                    let now = Clock::now();
                    if next > now {
                        std::thread::sleep(Duration::from_secs_f64(next - now));
                    } else {
                        next = now;
                    }
                }
            })
            .map_err(|error| error.to_string())?;
        *self.running.lock().unwrap() = Some(Running { stop, thread: Some(thread), geometry, config: shared_config });
        Ok(geometry)
    }

    fn update(&self, config: CaptureConfig, _display_id: Option<u32>) -> Result<Geometry, String> {
        let geometry = self.geometry_for(&config);
        match self.running.lock().unwrap().as_mut() {
            Some(running) => {
                *running.config.lock().unwrap() = config;
                running.geometry = geometry;
                Ok(geometry)
            }
            None => Err("the test pattern is not running".into()),
        }
    }

    fn stop(&self) {
        let running = self.running.lock().unwrap().take();
        if let Some(mut running) = running {
            running.stop.store(true, Ordering::Release);
            if let Some(thread) = running.thread.take() {
                let _ = thread.join();
            }
        }
    }

    fn geometry(&self) -> Option<Geometry> {
        self.running.lock().unwrap().as_ref().map(|running| running.geometry)
    }

    fn shows_a_display(&self) -> bool {
        false
    }
}

impl Drop for TestPattern {
    fn drop(&mut self) {
        FrameSource::stop(self);
    }
}
