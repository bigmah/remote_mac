//! The screen capturer against the real ScreenCaptureKit: displays are captured for a few
//! seconds (the system shows its recording indicator meanwhile). Needs Screen Recording
//! permission. `-- --nocapture` shows what arrived.
#![cfg(target_os = "macos")]

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use objc2_core_graphics::{
    CGDisplayBounds, CGDisplayCopyDisplayMode, CGDisplayMode, CGGetActiveDisplayList, CGMainDisplayID,
};
use objc2_core_video::{kCVPixelFormatType_32BGRA, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange};
use remotemac_core::Clock;
use remotemac_macos::capture::{CaptureConfig, CaptureHandlers, Geometry, ScreenCapturer, SystemAudio};

/// One capture at a time: what a test sees arrive is then its own.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone, Copy)]
struct Frame {
    width: usize,
    height: usize,
    pixel_format: u32,
    captured: u64,
    arrived: u64,
}

#[derive(Debug, Clone, Copy)]
struct Sound {
    planar: bool,
    channels: usize,
    /// Frames: samples in each channel.
    frames: usize,
    /// Every channel as long as the first, and every sample a number within reason.
    sound: bool,
    arrived: u64,
}

#[derive(Default)]
struct Seen {
    frames: Mutex<Vec<Frame>>,
    sounds: Mutex<Vec<Sound>>,
    stops: Mutex<Vec<String>>,
}

impl Seen {
    fn frames(&self) -> Vec<Frame> {
        self.frames.lock().unwrap().clone()
    }

    fn frames_since(&self, since: u64) -> Vec<Frame> {
        self.frames().into_iter().filter(|f| f.arrived >= since).collect()
    }

    fn sounds_since(&self, since: u64) -> Vec<Sound> {
        self.sounds.lock().unwrap().iter().filter(|s| s.arrived >= since).copied().collect()
    }

    /// The first frame that arrived at or after `since` (µs) and that `wanted` accepts.
    fn wait_for_frame(&self, since: u64, timeout: Duration, wanted: impl Fn(&Frame) -> bool) -> Option<Frame> {
        wait_for(timeout, || self.frames_since(since).into_iter().find(|f| wanted(f)))
    }

    fn wait_for_sound(&self, since: u64, timeout: Duration) -> Option<Sound> {
        wait_for(timeout, || self.sounds_since(since).into_iter().next())
    }
}

fn wait_for<T>(timeout: Duration, mut look: impl FnMut() -> Option<T>) -> Option<T> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(found) = look() {
            return Some(found);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn capturer(seen: &Arc<Seen>) -> ScreenCapturer {
    let (frames, sounds, stops) = (seen.clone(), seen.clone(), seen.clone());
    ScreenCapturer::new(CaptureHandlers {
        on_frame: Box::new(move |buffer, captured| {
            frames.frames.lock().unwrap().push(Frame {
                width: buffer.width(),
                height: buffer.height(),
                pixel_format: buffer.pixel_format(),
                captured,
                arrived: Clock::now_micros(),
            });
        }),
        on_audio: Box::new(move |audio| {
            let reasonable = |samples: &[f32]| samples.iter().all(|v| v.is_finite() && v.abs() <= 8.0);
            let sound = match audio {
                SystemAudio::Planar(planes) => Sound {
                    planar: true,
                    channels: planes.len(),
                    frames: planes.first().map_or(0, |p| p.len()),
                    sound: planes.iter().all(|p| p.len() == planes[0].len() && reasonable(p)),
                    arrived: Clock::now_micros(),
                },
                SystemAudio::Interleaved(samples) => Sound {
                    planar: false,
                    channels: 2,
                    frames: samples.len() / 2,
                    sound: samples.len() % 2 == 0 && reasonable(samples),
                    arrived: Clock::now_micros(),
                },
            };
            sounds.sounds.lock().unwrap().push(sound);
        }),
        on_stopped: Box::new(move |why| stops.stops.lock().unwrap().push(why)),
    })
}

fn active_displays() -> Vec<u32> {
    let mut displays = [0u32; 16];
    let mut count = 0u32;
    // SAFETY: room for 16 display IDs, and somewhere to say how many were written.
    unsafe { CGGetActiveDisplayList(displays.len() as u32, displays.as_mut_ptr(), &mut count) };
    displays[..count as usize].to_vec()
}

/// What the capturer should make of a request, worked out from what CoreGraphics says of the display.
fn expected_size(display: u32, max_width: usize, max_height: usize) -> (usize, usize) {
    let mode = CGDisplayCopyDisplayMode(display).expect("the display's mode");
    let (pixel_width, pixel_height) =
        (CGDisplayMode::pixel_width(Some(&mode)) as f64, CGDisplayMode::pixel_height(Some(&mode)) as f64);
    let fit = 1f64.min(max_width.max(320) as f64 / pixel_width).min(max_height.max(200) as f64 / pixel_height);
    let even = |pixels: f64| (((pixels * fit / 2.0).round() as usize) * 2).max(2);
    (even(pixel_width), even(pixel_height))
}

fn check_geometry(g: &Geometry, display: u32, max_width: usize, max_height: usize) {
    let bounds = CGDisplayBounds(display);
    assert_eq!(g.display_id, display);
    assert_eq!(
        (g.bounds.x, g.bounds.y, g.bounds.width, g.bounds.height),
        (bounds.origin.x, bounds.origin.y, bounds.size.width, bounds.size.height)
    );
    assert_eq!((g.stream_width, g.stream_height), expected_size(display, max_width, max_height));
    assert_eq!((g.stream_width % 2, g.stream_height % 2), (0, 0));
    assert_eq!(g.refresh_rate, ScreenCapturer::refresh_rate(display));
    assert!(g.refresh_rate > 1.0 && g.refresh_rate <= 1000.0, "refresh rate {}", g.refresh_rate);
}

fn check_frame(frame: &Frame, g: &Geometry, pixel_format: u32) {
    assert_eq!((frame.width, frame.height), (g.stream_width, g.stream_height));
    assert_eq!(frame.pixel_format, pixel_format);
    // When it was on the display, on the clock everything else here is timed by: about when
    // it got here. (The system stamps a frame with the refresh it is shown at, which can be a
    // few milliseconds after the frame is handed over.)
    let age = frame.arrived as i64 - frame.captured as i64;
    assert!((-50_000..2_000_000).contains(&age), "a frame captured {age} µs before it arrived");
}

fn check_sound(sound: &Sound) {
    // 48 kHz stereo, in blocks of some tens of milliseconds.
    assert!(sound.sound, "{sound:?}");
    assert_eq!(sound.channels, 2, "{sound:?}");
    assert!((1..=48_000).contains(&sound.frames), "{sound:?}");
}

const YUV: u32 = kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;

#[test]
fn captures_the_main_display() {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let main = CGMainDisplayID();
    let seen = Arc::new(Seen::default());
    let capturer = capturer(&seen);

    // Nothing is running yet.
    assert_eq!(capturer.geometry(), None);
    let config =
        CaptureConfig { max_width: 1280, max_height: 800, fps: 30, show_cursor: true, pixel_format: YUV, audio: true };
    assert_eq!(capturer.update(config, None), Err("Capture is not running".to_string()));
    capturer.stop();

    // Start: the main display, fitted into 1280 × 800.
    let before = Clock::now_micros();
    let started = capturer.start(config, None).expect("the capture to start");
    println!("started in {} ms: {started:?}", (Clock::now_micros() - before) / 1000);
    check_geometry(&started, main, 1280, 800);
    assert_eq!(capturer.geometry(), Some(started));
    let first = seen.wait_for_frame(before, Duration::from_secs(5), |_| true).expect("a first frame");
    println!("first frame {first:?}, shown {} µs before it arrived", first.arrived as i64 - first.captured as i64);
    check_frame(&first, &started, YUV);
    assert!(first.captured + 2_000_000 >= before, "a first frame from long before the capture");
    // Sound comes whether or not anything is playing.
    let sound = seen.wait_for_sound(before, Duration::from_secs(3)).expect("a first block of sound");
    println!("first block of sound {sound:?}");

    std::thread::sleep(Duration::from_millis(700));
    println!("{} frames and {} blocks of sound so far", seen.frames().len(), seen.sounds_since(0).len());
    for frame in seen.frames() {
        check_frame(&frame, &started, YUV);
    }

    // The same again changes nothing.
    assert_eq!(capturer.update(config, None), Ok(started));
    assert_eq!(capturer.geometry(), Some(started));

    // Smaller and slower, in place.
    let smaller = CaptureConfig { max_width: 640, max_height: 400, fps: 15, ..config };
    let before = Clock::now_micros();
    let updated = capturer.update(smaller, None).expect("the capture to change");
    let after = Clock::now_micros();
    println!("updated in {} ms: {updated:?}", (after - before) / 1000);
    check_geometry(&updated, main, 640, 400);
    assert!(updated.stream_width < started.stream_width && updated.stream_height < started.stream_height);
    assert_eq!(capturer.geometry(), Some(updated));
    // A screen that is not changing need not send another frame; what does come is the new size.
    let resized = seen.wait_for_frame(before, Duration::from_secs(2), |f| f.width == updated.stream_width);
    println!("first frame of the new size: {resized:?}");
    std::thread::sleep(Duration::from_millis(1300));
    let settled = after + 300_000;
    let late: Vec<Frame> = seen.frames_since(settled).into_iter().filter(|f| f.arrived < settled + 1_000_000).collect();
    for frame in &late {
        check_frame(frame, &updated, YUV);
    }
    let gaps: Vec<i64> = late.windows(2).map(|w| (w[1].captured as i64 - w[0].captured as i64) / 1000).collect();
    println!("{} frames in a second at 15 a second; gaps (ms) {gaps:?}", late.len());
    // However much the screen changes, about 15 a second and not the 30 of before.
    assert!(late.len() <= 24, "{} frames in a second when 15 were asked for", late.len());

    // Without sound: none once the change has been made. Then with it again.
    let silent = CaptureConfig { audio: false, ..smaller };
    assert_eq!(capturer.update(silent, None), Ok(updated));
    let after = Clock::now_micros();
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(seen.sounds_since(after).len(), 0, "sound when none was asked for");
    assert_eq!(capturer.update(smaller, None), Ok(updated));
    let after = Clock::now_micros();
    let sound = seen.wait_for_sound(after, Duration::from_secs(3)).expect("sound again");
    println!("sound again after {} ms", (sound.arrived - after) / 1000);

    // Another pixel format, in place.
    let bgra = CaptureConfig { pixel_format: kCVPixelFormatType_32BGRA, ..smaller };
    let before = Clock::now_micros();
    assert_eq!(capturer.update(bgra, None), Ok(updated));
    let after = Clock::now_micros();
    let frame = seen.wait_for_frame(before, Duration::from_secs(2), |f| f.pixel_format == kCVPixelFormatType_32BGRA);
    println!("first BGRA frame: {frame:?}");
    std::thread::sleep(Duration::from_millis(400));
    for frame in seen.frames_since(after + 300_000) {
        check_frame(&frame, &updated, kCVPixelFormatType_32BGRA);
    }

    // Stop: nothing arrives after, and what was captured is still what `geometry` says.
    let before = Clock::now_micros();
    capturer.stop();
    println!("stopped in {} ms", (Clock::now_micros() - before) / 1000);
    let (frames, sounds) = (seen.frames().len(), seen.sounds_since(0).len());
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(
        (seen.frames().len(), seen.sounds_since(0).len()),
        (frames, sounds),
        "frames or sound after the capture stopped"
    );
    assert_eq!(capturer.geometry(), Some(updated));
    assert_eq!(capturer.update(config, None), Err("Capture is not running".to_string()));
    capturer.stop();

    let sounds = seen.sounds_since(0);
    sounds.iter().for_each(check_sound);
    println!(
        "{frames} frames and {} blocks of sound in all ({} planar, {} frames each at first)",
        sounds.len(),
        sounds.iter().filter(|s| s.planar).count(),
        sounds[0].frames
    );

    // Started again, by the display's own ID and without sound.
    let quiet = CaptureConfig { audio: false, ..config };
    let before = Clock::now_micros();
    let again = capturer.start(quiet, Some(main)).expect("the capture to start again");
    assert_eq!(again, started);
    let frame = seen.wait_for_frame(before, Duration::from_secs(5), |_| true).expect("a first frame again");
    check_frame(&frame, &again, YUV);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(seen.sounds_since(before).len(), 0, "sound when none was asked for");
    capturer.stop();

    // The capture never ended by itself.
    assert_eq!(*seen.stops.lock().unwrap(), Vec::<String>::new());
}

#[test]
fn follows_to_another_display() {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let main = CGMainDisplayID();
    let Some(other) = active_displays().into_iter().find(|&d| d != main) else {
        println!("only one display: nothing to follow to");
        return;
    };
    let seen = Arc::new(Seen::default());
    let capturer = capturer(&seen);
    let config =
        CaptureConfig { max_width: 960, max_height: 600, fps: 30, show_cursor: false, pixel_format: YUV, audio: false };

    let started = capturer.start(config, None).expect("the capture to start");
    check_geometry(&started, main, 960, 600);
    seen.wait_for_frame(0, Duration::from_secs(5), |_| true).expect("a first frame");

    // The other display, without a new stream.
    let before = Clock::now_micros();
    let moved = capturer.update(config, Some(other)).expect("the capture to move");
    let after = Clock::now_micros();
    println!("moved in {} ms: {moved:?}", (after - before) / 1000);
    check_geometry(&moved, other, 960, 600);
    assert_eq!(capturer.geometry(), Some(moved));
    let frame = seen.wait_for_frame(before, Duration::from_secs(2), |f| {
        (f.width, f.height) == (moved.stream_width, moved.stream_height)
    });
    println!("first frame of the other display: {frame:?}");
    std::thread::sleep(Duration::from_millis(500));
    for frame in seen.frames_since(after + 300_000) {
        check_frame(&frame, &moved, YUV);
    }

    // And back.
    let back = capturer.update(config, None).expect("the capture to move back");
    assert_eq!(back, started);
    capturer.stop();
    assert_eq!(*seen.stops.lock().unwrap(), Vec::<String>::new());
}

#[test]
fn a_display_that_is_not_there_gives_way_to_one_that_is() {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let seen = Arc::new(Seen::default());
    let capturer = capturer(&seen);
    let config =
        CaptureConfig { max_width: 640, max_height: 400, fps: 30, show_cursor: true, pixel_format: YUV, audio: false };

    // It is looked for ten times, 50 ms apart, in case it has only just appeared; then, as in
    // the Swift, whichever display is listed first is captured.
    let before = Instant::now();
    let started = capturer.start(config, Some(0x7fff_0001)).expect("a capture of some display");
    assert!(before.elapsed() >= Duration::from_millis(450), "gave up after {:?}", before.elapsed());
    assert!(active_displays().contains(&started.display_id), "{started:?}");
    check_geometry(&started, started.display_id, 640, 400);
    capturer.stop();
}

#[test]
fn a_capturer_let_go_of_stops_capturing() {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let seen = Arc::new(Seen::default());
    let capturer = capturer(&seen);
    let config =
        CaptureConfig { max_width: 640, max_height: 400, fps: 60, show_cursor: true, pixel_format: YUV, audio: true };
    capturer.start(config, None).expect("the capture to start");
    seen.wait_for_frame(0, Duration::from_secs(5), |_| true).expect("a first frame");
    seen.wait_for_sound(0, Duration::from_secs(3)).expect("a first block of sound");

    drop(capturer);
    // Not waited for, but soon: sound would otherwise go on coming, 50 blocks a second.
    std::thread::sleep(Duration::from_millis(500));
    let after = Clock::now_micros();
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!((seen.frames_since(after).len(), seen.sounds_since(after).len()), (0, 0), "still capturing");
    assert_eq!(*seen.stops.lock().unwrap(), Vec::<String>::new());
}
