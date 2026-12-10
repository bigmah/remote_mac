//! A camera and a microphone that aren't: a drawn picture thirty times a second and a quiet
//! tone. For trying out what a viewer sends a host, and when, with nothing of this Mac's
//! switched on and nothing asked of whoever is using it ([`ViewerSettings::stand_in_devices`]).
//!
//! [`ViewerSettings::stand_in_devices`]: super::ViewerSettings::stand_in_devices

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use remotemac_core::{AudioWire, Clock, PcmPacketizer};
use remotemac_macos::PixelBuffer;

/// The picture's size and how often there is another: a camera's, more or less.
const WIDTH: usize = 640;
const HEIGHT: usize = 360;
const FRAMES_A_SECOND: u32 = 30;
/// The tone: an A, quiet.
const TONE_HERTZ: f64 = 440.0;
const TONE_LEVEL: f32 = 0.2;

struct Running {
    stop: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

impl Running {
    /// `each` over and over, `period` apart, on a thread of its own until stopped.
    fn every(name: &str, period: Duration, mut each: impl FnMut(u64) + Send + 'static) -> Option<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        let thread = std::thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                let mut next = Instant::now();
                let mut number = 0u64;
                while !stopping.load(Ordering::Acquire) {
                    each(number);
                    number += 1;
                    next += period;
                    let now = Instant::now();
                    if next > now {
                        std::thread::sleep(next - now);
                    } else {
                        next = now; // fell behind: carry on from here, not in a burst
                    }
                }
            })
            .ok()?;
        Some(Self { stop, thread })
    }

    /// Stops it, and waits until it has: nothing more comes of it after this.
    fn finish(self) {
        self.stop.store(true, Ordering::Release);
        let _ = self.thread.join();
    }
}

#[derive(Default)]
pub(crate) struct StandIns {
    camera: Mutex<Option<Running>>,
    mic: Mutex<Option<Running>>,
    applying: Mutex<()>,
}

impl StandIns {
    /// Held by whoever is working out whether they should be running, so that two who work
    /// it out at once don't undo each other.
    pub(crate) fn applying(&self) -> MutexGuard<'_, ()> {
        self.applying.lock().unwrap()
    }

    pub(crate) fn camera_is_running(&self) -> bool {
        self.camera.lock().unwrap().is_some()
    }

    pub(crate) fn mic_is_running(&self) -> bool {
        self.mic.lock().unwrap().is_some()
    }

    /// Starts the picture: `on_frame` is given each one and when it was made (µs on
    /// `remotemac_core::Clock`), as a camera's would be.
    pub(crate) fn start_camera(&self, on_frame: impl Fn(PixelBuffer, u64) + Send + 'static) {
        let mut camera = self.camera.lock().unwrap();
        if camera.is_some() {
            return;
        }
        *camera = Running::every("remotemac.viewer.stand-in-camera", Duration::from_secs(1) / FRAMES_A_SECOND, move |number| {
            if let Some(buffer) = PixelBuffer::bgra(WIDTH, HEIGHT) {
                draw(&buffer, number);
                on_frame(buffer, Clock::now_micros());
            }
        });
    }

    pub(crate) fn stop_camera(&self) {
        let running = self.camera.lock().unwrap().take();
        if let Some(running) = running {
            running.finish();
        }
    }

    /// Starts the tone: `on_packet` is given it as a microphone's sound goes on the wire, a
    /// packet at a time with the index of its first sample.
    pub(crate) fn start_mic(&self, on_packet: impl Fn(&[u8], u32) + Send + 'static) {
        let mut mic = self.mic.lock().unwrap();
        if mic.is_some() {
            return;
        }
        let frames = AudioWire::FRAMES_PER_PACKET;
        let period = Duration::from_secs_f64(frames as f64 / AudioWire::SAMPLE_RATE);
        let mut packetizer = PcmPacketizer::new(1);
        let mut samples = vec![0f32; frames];
        *mic = Running::every("remotemac.viewer.stand-in-mic", period, move |number| {
            let first = number * frames as u64;
            for (index, sample) in samples.iter_mut().enumerate() {
                let seconds = (first + index as u64) as f64 / AudioWire::SAMPLE_RATE;
                *sample = TONE_LEVEL * (seconds * TONE_HERTZ * std::f64::consts::TAU).sin() as f32;
            }
            packetizer.append_interleaved(&samples, &on_packet);
        });
    }

    pub(crate) fn stop_mic(&self) {
        let running = self.mic.lock().unwrap().take();
        if let Some(running) = running {
            running.finish();
        }
    }
}

impl Drop for StandIns {
    fn drop(&mut self) {
        self.stop_camera();
        self.stop_mic();
    }
}

/// A grey field with a light bar that crosses it once every two seconds: enough to see that
/// the picture is this one, and that it moves.
fn draw(buffer: &PixelBuffer, number: u64) {
    let (width, height) = (buffer.width(), buffer.height());
    let bar_width = width / 16;
    let bar = (number as usize * width / (2 * FRAMES_A_SECOND as usize)) % width;
    buffer.fill(|bytes, bytes_per_row| {
        for row in bytes.chunks_exact_mut(bytes_per_row).take(height) {
            for (x, pixel) in row[..width * 4].chunks_exact_mut(4).enumerate() {
                let level = if x >= bar && x < bar + bar_width { 230 } else { 70 };
                pixel.copy_from_slice(&[level, level, level, 255]);
            }
        }
    });
}
