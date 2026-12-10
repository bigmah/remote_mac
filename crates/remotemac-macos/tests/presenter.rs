//! The frame presenter, without a window: a layer that is in no window still takes sample
//! buffers. Synthetic frames go in as a decoder would give them, a thread stands in for the
//! display link, and what comes out of `on_presented` is held against the refresh grid.
//!
//! Run with `--nocapture` to see how punctual the presenting thread was.

use std::ffi::CStr;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use objc2_core_foundation::{CFDictionary, CFRetained, CFString, CFType};
use objc2_core_video::{
    CVPixelBuffer, CVPixelBufferCreate, CVPixelBufferGetBaseAddress, CVPixelBufferGetBytesPerRow, CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags,
    CVPixelBufferUnlockBaseAddress, kCVPixelBufferIOSurfacePropertiesKey, kCVPixelFormatType_32BGRA, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
};
use remotemac_core::Clock;
use remotemac_core::log::Level;
use remotemac_macos::PixelBuffer;
use remotemac_macos::codec::DecodedFrame;
use remotemac_macos::presenter::{FramePresenter, HAND_OVER_LEAD, Presented, REFRESHES_TO_GLASS, Surface};

const THREAD_NAME: &str = "remotemac.viewer.present";

// ------------------------------------------------------------ what the tests are made of

/// One test at a time: they count the process's presenting threads, and measure how punctual
/// one is.
fn alone() -> MutexGuard<'static, ()> {
    static ALONE: Mutex<()> = Mutex::new(());
    let guard = ALONE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    remotemac_core::log::set_sink(|level, message| {
        if level == Level::Error {
            ERRORS.lock().unwrap().push(message.to_string());
        }
    });
    ERRORS.lock().unwrap().clear();
    assert!(no_presenting_thread_soon(), "a presenting thread was left behind by an earlier test");
    guard
}

/// What has been logged as an error (that the presenting thread could not be made real-time, say).
static ERRORS: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// With the presenter and its surfaces dropped, the presenting thread ends; and nothing went
/// wrong on the way that was only logged.
fn ended_cleanly() {
    assert!(no_presenting_thread_soon(), "the presenting thread outlived the presenter and its surfaces");
    let errors = ERRORS.lock().unwrap().clone();
    assert!(errors.is_empty(), "errors were logged: {errors:?}");
}

fn sleep(seconds: f64) {
    std::thread::sleep(Duration::from_secs_f64(seconds));
}

fn sleep_until(time: f64) {
    let now = Clock::now();
    if time > now {
        sleep(time - now);
    }
}

/// Waits (for up to `limit` seconds) until `done` says so.
fn wait_for(limit: f64, done: impl Fn() -> bool) -> bool {
    let deadline = Clock::now() + limit;
    while Clock::now() < deadline {
        if done() {
            return true;
        }
        sleep(0.002);
    }
    done()
}

/// A picture as a decoder would give it: IOSurface-backed, with `number` painted into it.
fn pixel_buffer(width: usize, height: usize, format: u32, number: usize) -> PixelBuffer {
    let surface_properties = CFDictionary::<CFString, CFType>::empty();
    // SAFETY: a constant of Core Video's.
    let key = unsafe { kCVPixelBufferIOSurfacePropertiesKey };
    let attributes = CFDictionary::<CFString, CFType>::from_slices(&[key], &[surface_properties.as_ref()]);
    let mut out: *mut CVPixelBuffer = ptr::null_mut();
    // SAFETY: the attributes are a dictionary of the kind asked for, and `out` is a valid place for the result.
    let status = unsafe { CVPixelBufferCreate(None, width, height, format, Some(attributes.as_ref()), NonNull::from(&mut out)) };
    assert_eq!(status, 0, "CVPixelBufferCreate");
    // SAFETY: created just above, and ours to release.
    let buffer = unsafe { CFRetained::from_raw(NonNull::new(out).expect("a pixel buffer")) };
    // SAFETY: the base address is valid between lock and unlock, for at least one row.
    unsafe {
        CVPixelBufferLockBaseAddress(&buffer, CVPixelBufferLockFlags::empty());
        let base = CVPixelBufferGetBaseAddress(&buffer).cast::<u8>();
        if !base.is_null() {
            ptr::write_bytes(base, (number % 251) as u8, CVPixelBufferGetBytesPerRow(&buffer).min(64));
        }
        CVPixelBufferUnlockBaseAddress(&buffer, CVPixelBufferLockFlags::empty());
    }
    PixelBuffer::new(buffer)
}

fn frame(buffer: &PixelBuffer, capture_time_micros: u64, still: bool) -> DecodedFrame {
    DecodedFrame { pixel_buffer: buffer.clone(), capture_time_micros, still, keyframe: false, decode_millis: 1.25 }
}

/// How many references there are to a buffer: one if only the test has it.
fn references(buffer: &PixelBuffer) -> usize {
    buffer.as_cv().retain_count()
}

/// A surface, and what it has reported.
struct Picture {
    surface: Surface,
    /// Each frame presented, and when `on_presented` was called for it.
    shown: Arc<Mutex<Vec<(Presented, f64)>>>,
    failures: Arc<AtomicUsize>,
    /// `on_presented` was called on some other thread than the presenting one.
    strayed: Arc<AtomicBool>,
}

impl Picture {
    fn new(presenter: &Arc<FramePresenter>) -> Self {
        let shown = Arc::new(Mutex::new(Vec::new()));
        let failures = Arc::new(AtomicUsize::new(0));
        let strayed = Arc::new(AtomicBool::new(false));
        let surface = presenter.surface(
            {
                let (shown, strayed) = (shown.clone(), strayed.clone());
                move |presented| {
                    let at = Clock::now();
                    if std::thread::current().name() != Some(THREAD_NAME) {
                        strayed.store(true, Ordering::Relaxed);
                    }
                    shown.lock().unwrap().push((presented, at));
                }
            },
            {
                let failures = failures.clone();
                move || {
                    failures.fetch_add(1, Ordering::Relaxed);
                }
            },
        );
        Self { surface, shown, failures, strayed }
    }

    fn count(&self) -> usize {
        self.shown.lock().unwrap().len()
    }

    fn shown(&self) -> Vec<(Presented, f64)> {
        self.shown.lock().unwrap().clone()
    }
}

/// Stands in for the view's display link: tells the presenter of each refresh of a display that
/// refreshes `hz` times a second, from an ordinary thread that is as late as such threads are,
/// and with the few microseconds by which a display's account of itself shifts between reports.
struct Link {
    origin: f64,
    period: f64,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Link {
    fn start(presenter: &Arc<FramePresenter>, hz: f64) -> Self {
        let period = 1.0 / hz;
        let origin = Clock::now() + 0.00123;
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let (presenter, stop) = (presenter.clone(), stop.clone());
            std::thread::spawn(move || {
                let mut noise = 0x2545_f491u32;
                while !stop.load(Ordering::Relaxed) {
                    let now = Clock::now();
                    noise = noise.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    let shift = ((noise >> 16) as f64 / 65_536.0 - 0.5) * 0.000_010;
                    let timestamp = origin + ((now - origin) / period).floor() * period + shift;
                    presenter.refresh(timestamp, timestamp + period);
                    sleep_until(timestamp + period + 0.0005);
                }
            })
        };
        // Heard from before anything is presented.
        sleep(period * 2.0);
        Self { origin, period, stop, thread: Some(thread) }
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Gives `surface` the `buffers` one after another as a decoder would: `fps` a second from
/// `start`, each captured `1/fps` after the one before.
fn feed(surface: &Surface, buffers: &[PixelBuffer], start: f64, fps: f64, capture_base: u64) {
    for (number, buffer) in buffers.iter().enumerate() {
        sleep_until(start + number as f64 / fps);
        surface.enqueue(frame(buffer, capture_time(capture_base, fps, number), false));
    }
}

fn capture_time(capture_base: u64, fps: f64, number: usize) -> u64 {
    capture_base + (number as f64 * 1e6 / fps).round() as u64
}

/// How far `value` is from a whole number.
fn off_whole(value: f64) -> f64 {
    (value - value.round()).abs()
}

fn micros(seconds: f64) -> f64 {
    (seconds * 1e6).round()
}

/// The middle one of some times, and what they come to in words.
fn typical(mut times: Vec<f64>) -> (f64, String) {
    assert!(!times.is_empty());
    times.sort_by(f64::total_cmp);
    let (middle, most, worst) = (times[times.len() / 2], times[times.len() * 95 / 100], times[times.len() - 1]);
    (middle, format!("{} µs typically, {} µs for 95 in 100, {} µs at worst", micros(middle), micros(most), micros(worst)))
}

// ------------------------------------------------------------ looking at the process's threads

#[repr(C)]
#[derive(Debug, Default, Clone, Copy, PartialEq)]
struct TimeConstraint {
    period: u32,
    computation: u32,
    constraint: u32,
    preemptible: i32,
}

#[repr(C)]
struct Timebase {
    numer: u32,
    denom: u32,
}

unsafe extern "C" {
    static mach_task_self_: libc::mach_port_t;
    fn mach_port_deallocate(task: libc::mach_port_t, name: libc::mach_port_t) -> libc::kern_return_t;
    fn mach_timebase_info(info: *mut Timebase) -> libc::kern_return_t;
    fn mach_wait_until(deadline: u64) -> libc::kern_return_t;
}

/// The presenting threads in this process: for each, its real-time terms if it is real-time.
fn presenting_threads() -> Vec<Option<TimeConstraint>> {
    let mut found = Vec::new();
    // SAFETY: the list the kernel gives is `count` thread ports long, each of them and the list
    // itself ours to give back; the name buffer is as long as it is said to be.
    unsafe {
        let task = mach_task_self_;
        let mut list: libc::thread_act_array_t = ptr::null_mut();
        let mut count: libc::mach_msg_type_number_t = 0;
        assert_eq!(libc::task_threads(task, &mut list, &mut count), libc::KERN_SUCCESS);
        for index in 0..count as usize {
            let port = *list.add(index);
            let thread = libc::pthread_from_mach_thread_np(port);
            let mut name = [0 as libc::c_char; 64];
            let named = thread != 0 && libc::pthread_getname_np(thread, name.as_mut_ptr(), name.len()) == 0;
            if named && CStr::from_ptr(name.as_ptr()).to_bytes() == THREAD_NAME.as_bytes() {
                let mut policy = TimeConstraint::default();
                let mut size = (size_of::<TimeConstraint>() / size_of::<libc::integer_t>()) as libc::mach_msg_type_number_t;
                let mut default = 0;
                let flavor = libc::THREAD_TIME_CONSTRAINT_POLICY as libc::thread_policy_flavor_t;
                let result = libc::thread_policy_get(port, flavor, (&raw mut policy).cast(), &mut size, &mut default);
                // The kernel answers with the default terms, and says so, for a thread that is not real-time.
                found.push((result == libc::KERN_SUCCESS && default == 0).then_some(policy));
            }
            mach_port_deallocate(task, port);
        }
        libc::vm_deallocate(task, list as libc::vm_address_t, count as usize * size_of::<libc::thread_act_t>());
    }
    found
}

fn no_presenting_thread_soon() -> bool {
    wait_for(1.0, || presenting_threads().is_empty())
}

/// How many of `mach_absolute_time`'s ticks there are in a second.
fn ticks_per_second() -> f64 {
    let mut timebase = Timebase { numer: 0, denom: 0 };
    // SAFETY: `timebase` is a valid place to write the two numbers to.
    unsafe { mach_timebase_info(&mut timebase) };
    1e9 * timebase.denom as f64 / timebase.numer as f64
}

/// How late timed waits come back on an ordinary thread, the way the presenting thread makes
/// them: something to hold its punctuality against.
fn ordinary_thread_lateness(period: f64, waits: usize) -> Vec<f64> {
    std::thread::spawn(move || {
        let mut late = Vec::new();
        for _ in 0..waits {
            let appointment = ((Clock::now() + 0.001) / period).ceil() * period;
            // SAFETY: no pointers.
            unsafe { mach_wait_until((appointment * ticks_per_second()) as u64) };
            late.push(Clock::now() - appointment);
        }
        late
    })
    .join()
    .unwrap()
}

// ------------------------------------------------------------ frames in step with the display

struct Stream {
    fps: f64,
    capture_base: u64,
    buffers: Vec<PixelBuffer>,
}

impl Stream {
    /// A second of numbered frames; half-way through, the picture changes size.
    fn new(fps: f64, capture_base: u64, format: u32, sizes: [(usize, usize); 2]) -> Self {
        let count = fps.round() as usize;
        let buffers = (0..count).map(|number| pixel_buffer(sizes[number * 2 / count].0, sizes[number * 2 / count].1, format, number)).collect();
        Self { fps, capture_base, buffers }
    }
}

/// Two pictures fed a second of frames each, on a display the presenter hears of from a display
/// link (`link_hz`) or is only told the rate of (`display_fps`).
fn in_step(link_hz: Option<f64>, display_fps: usize, fps: [f64; 2]) {
    let _alone = alone();
    let presenter = FramePresenter::new();
    presenter.set_display_fps(display_fps);
    let link = link_hz.map(|hz| Link::start(&presenter, hz));
    let period = link.as_ref().map_or(1.0 / display_fps as f64, |link| link.period);
    let pictures = [Picture::new(&presenter), Picture::new(&presenter)];
    let streams = [
        Stream::new(fps[0], 5_000_000_000, kCVPixelFormatType_32BGRA, [(320, 180), (256, 144)]),
        Stream::new(fps[1], 9_000_000_000, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange, [(192, 108), (320, 200)]),
    ];
    assert_eq!(presenter.wakeups(), 0);
    for picture in &pictures {
        picture.surface.start();
    }

    // Feed both, the second a few milliseconds out of step with the first, and meanwhile watch
    // the presenting thread keep its appointments: a thousand looks a second catch each one.
    let start = Clock::now() + 0.05;
    let mut late = Vec::new();
    std::thread::scope(|scope| {
        let feeders = [0, 1].map(|index| {
            let (surface, stream) = (&pictures[index].surface, &streams[index]);
            scope.spawn(move || feed(surface, &stream.buffers, start + index as f64 * 0.0045, stream.fps, stream.capture_base))
        });
        let mut before = presenter.punctuality();
        while feeders.iter().any(|feeder| !feeder.is_finished()) {
            sleep(0.001);
            let now = presenter.punctuality();
            if now.wakeups == before.wakeups + 1 {
                late.push(now.late_total - before.late_total);
            }
            before = now;
        }
    });
    // Whatever is still waiting for its refresh gets it.
    sleep(0.3);

    let threads = presenting_threads();
    assert_eq!(threads.len(), 1, "one presenting thread for both pictures");
    let terms = threads[0].expect("the presenting thread is real-time");
    // The Swift presenter's terms, in mach ticks: every 1/120 s, 0.5 ms of work, done within
    // 1.5 ms. (The kernel answers with at least half the constraint for the work, whatever was asked.)
    let ticks = ticks_per_second();
    println!("  presenting thread: real-time, {terms:?} at {ticks} ticks a second");
    assert_eq!((terms.period, terms.constraint, terms.preemptible), ((ticks / 120.0) as u32, (ticks * 0.0015) as u32, 1));
    assert!(terms.computation >= (ticks * 0.0005) as u32 && terms.computation <= terms.constraint, "{terms:?}");

    let mut grids = Vec::new();
    for (index, (picture, stream)) in pictures.iter().zip(&streams).enumerate() {
        let shown = picture.shown();
        let sent = stream.buffers.len();
        let stats = picture.surface.pacing();
        println!("  picture {index}: {sent} sent at {} fps, {} presented; {stats:?}", stream.fps, shown.len());
        assert!(!picture.strayed.load(Ordering::Relaxed), "on_presented is called on the presenting thread");
        assert_eq!(picture.failures.load(Ordering::Relaxed), 0);

        // Nearly all of them (the pacer may pass over a few), and every one accounted for.
        assert!(shown.len() * 10 >= sent * 9, "{} of {sent} presented", shown.len());
        assert_eq!(stats.shown, shown.len());
        assert_eq!(stats.shown + stats.skipped, sent);

        let mut handed_over = Vec::new();
        let mut numbers = Vec::new();
        let mut last: Option<(usize, f64)> = None;
        for (presented, at) in &shown {
            // Which frame it was: they are presented in the order they were captured in.
            let number = ((presented.capture * 1e6 - stream.capture_base as f64) * stream.fps / 1e6).round() as usize;
            assert_eq!(micros(presented.capture) as u64, capture_time(stream.capture_base, stream.fps, number));
            let buffer = &stream.buffers[number];
            assert_eq!((presented.width, presented.height), (buffer.width(), buffer.height()));
            assert!(!presented.still);
            assert_eq!(presented.decode_millis, 1.25);
            assert!(presented.waited >= 0.0 && presented.waited < 0.2, "waited {}", presented.waited);
            assert!((presented.refresh_period - period).abs() < 0.000_05, "refreshes {} apart", presented.refresh_period);

            // One frame for a refresh at most: each is whole refreshes after the one before.
            if let Some((last_number, last_glass)) = last {
                assert!(number > last_number, "frame {number} after frame {last_number}");
                let refreshes = (presented.glass - last_glass) / period;
                assert!(refreshes > 0.9 && off_whole(refreshes) < 0.01, "frames {last_number} and {number} are {refreshes} refreshes apart");
            }
            last = Some((number, presented.glass));

            // On the display's own refreshes, and handed over before the one it was meant for
            // (which is `REFRESHES_TO_GLASS` before the glass), not before the appointment.
            let origin = link.as_ref().map_or(0.0, |link| link.origin);
            assert!(off_whole((presented.glass - origin) / period) < 0.01, "glass {} is not on the display's refreshes", presented.glass);
            let refresh = presented.glass - REFRESHES_TO_GLASS * presented.refresh_period;
            handed_over.push(at - (refresh - HAND_OVER_LEAD));
            numbers.push(number);
            grids.push(presented.glass);
        }
        let earliest = handed_over.iter().copied().fold(f64::INFINITY, f64::min);
        let mut slowest: Vec<_> = handed_over.iter().copied().zip(numbers).collect();
        slowest.sort_by(|a, b| b.0.total_cmp(&a.0));
        let slowest: Vec<_> = slowest.iter().take(3).map(|(time, number)| format!("frame {number} ({} µs)", micros(*time))).collect();
        let (middle, times) = typical(handed_over);
        println!("  picture {index}: handed over, after the appointment: {times}, {} µs at best; the slowest: {}", micros(earliest), slowest.join(", "));
        assert!(earliest > -0.000_05, "a frame was handed over {} µs before its appointment", micros(-earliest));
        assert!(middle < HAND_OVER_LEAD, "frames are typically handed over {} µs after the appointment: not before the refresh", micros(middle));
    }
    // Both pictures keep the same appointments.
    assert!(grids.iter().all(|glass| off_whole((glass - grids[0]) / period) < 0.01));

    // An appointment for each refresh while it has been awake (the second of frames, and a little
    // before and after), and kept: an ordinary thread's timed waits come back later than the whole
    // margin there is.
    let all = presenter.punctuality();
    let (middle, times) = typical(late);
    let (average, worst) = (micros(all.late_total / all.wakeups as f64), micros(all.late_max));
    println!("  presenting thread: woke late by {times} (of the appointments watched); {average} µs on average, {worst} µs at worst (of all {})", all.wakeups);
    println!("  an ordinary thread, for comparison: woke late by {}", typical(ordinary_thread_lateness(period, 120)).1);
    assert!(all.wakeups as f64 > 1.0 / period && (all.wakeups as f64) < 3.0 / period, "{} appointments", all.wakeups);
    assert!(middle < 0.000_3, "the presenting thread typically woke {} µs late", micros(middle));

    drop(pictures);
    drop(link);
    drop(presenter);
    ended_cleanly();
}

#[test]
fn in_step_with_a_120_hz_display_link() {
    println!("120 Hz display link, 60 fps:");
    in_step(Some(120.0), 60, [60.0, 60.0]);
}

#[test]
fn in_step_with_a_60_hz_display_link() {
    println!("60 Hz display link, 60 fps:");
    in_step(Some(60.0), 120, [60.0, 60.0]);
}

#[test]
fn in_step_with_no_display_link() {
    println!("no display link (told 60 Hz), 60 fps:");
    in_step(None, 60, [60.0, 60.0]);
}

#[test]
fn in_step_at_different_rates() {
    println!("120 Hz display link, 30 and 120 fps:");
    in_step(Some(120.0), 60, [30.0, 120.0]);
}

// ------------------------------------------------------------ the rest

/// What the display is said to do is kept within reason, and a display link that makes no sense
/// is not listened to.
#[test]
fn the_refresh_period_is_kept_within_reason() {
    let _alone = alone();
    let presenter = FramePresenter::new();
    let picture = Picture::new(&presenter);
    let buffer = pixel_buffer(64, 64, kCVPixelFormatType_32BGRA, 0);
    picture.surface.start();
    // What a frame is told of the display, once `change` has been made.
    let period_after = |change: &dyn Fn()| {
        change();
        // The appointment already made is on the old terms: let it pass.
        sleep(0.08);
        let sent = picture.count() + 1;
        picture.surface.enqueue(frame(&buffer, sent as u64 * 1_000_000, false));
        assert!(wait_for(0.5, || picture.count() == sent), "frame {sent} was not presented");
        picture.shown()[sent - 1].0
    };
    let presented = period_after(&|| {});
    assert_eq!(presented.refresh_period, 1.0 / 60.0);
    assert!(off_whole(presented.glass * 60.0) < 1e-6);
    assert!(!presented.paced && !presented.still);
    assert_eq!(period_after(&|| presenter.set_display_fps(1000)).refresh_period, 1.0 / 240.0);
    assert_eq!(period_after(&|| presenter.set_display_fps(1)).refresh_period, 1.0 / 30.0);
    assert_eq!(period_after(&|| presenter.set_display_fps(120)).refresh_period, 1.0 / 120.0);
    // Refreshes a second apart, or a millisecond: not a display.
    assert_eq!(period_after(&|| presenter.refresh(10.0, 11.0)).refresh_period, 1.0 / 120.0);
    assert_eq!(period_after(&|| presenter.refresh(10.0, 10.001)).refresh_period, 1.0 / 120.0);
    // Once the display has said, it is the display that is believed.
    let now = Clock::now();
    let presented = period_after(&|| presenter.refresh(now, now + 0.01));
    assert!((presented.refresh_period - 0.01).abs() < 1e-8);
    assert!(off_whole((presented.glass - now) / 0.01) < 1e-6);
    assert_eq!(period_after(&|| presenter.set_display_fps(60)).refresh_period, presented.refresh_period);
    assert_eq!(picture.surface.pacing().shown, picture.count());

    drop(picture);
    drop(presenter);
    ended_cleanly();
}

/// A re-encode of a still picture, and any frame when frames are not held to a schedule, goes
/// up at the next refresh.
#[test]
fn stills_and_unsmoothed_frames_go_up_at_the_next_refresh() {
    let _alone = alone();
    let presenter = FramePresenter::new();
    presenter.set_display_fps(120);
    let period = 1.0 / 120.0;
    let picture = Picture::new(&presenter);
    let buffers: Vec<_> = (0..30).map(|number| pixel_buffer(128, 72, kCVPixelFormatType_32BGRA, number)).collect();
    picture.surface.set_smooth(false);
    picture.surface.set_smooth(false);
    picture.surface.start();
    picture.surface.start();
    let start = Clock::now() + 0.02;
    for (number, buffer) in buffers.iter().enumerate() {
        sleep_until(start + number as f64 / 60.0);
        picture.surface.enqueue(frame(buffer, 1_000_000 + number as u64 * 16_667, number % 5 == 4));
    }
    sleep(0.1);
    let shown = picture.shown();
    assert_eq!(shown.len(), buffers.len());
    for (number, (presented, _)) in shown.iter().enumerate() {
        assert_eq!(micros(presented.capture) as u64, 1_000_000 + number as u64 * 16_667);
        assert_eq!(presented.still, number % 5 == 4);
        assert!(!presented.paced);
        // Handed over at the first appointment after it arrived: within a refresh.
        assert!(presented.waited < period + 0.002, "frame {number} waited {} µs", micros(presented.waited));
    }
    let stats = picture.surface.pacing();
    assert_eq!((stats.shown, stats.skipped), (buffers.len(), 0));

    // Held to a schedule again: frames of a motion are paced.
    picture.surface.set_smooth(true);
    let start = Clock::now() + 0.02;
    for (number, buffer) in buffers.iter().enumerate() {
        sleep_until(start + number as f64 / 60.0);
        picture.surface.enqueue(frame(buffer, 9_000_000 + number as u64 * 16_667, false));
    }
    sleep(0.2);
    let shown = picture.shown();
    let paced = shown[buffers.len()..].iter().filter(|(presented, _)| presented.paced).count();
    assert!(paced + 5 >= buffers.len(), "{paced} of {} frames were paced", buffers.len());

    drop(picture);
    drop(presenter);
    ended_cleanly();
}

#[test]
fn a_stopped_surface_presents_nothing_and_drops_what_it_is_given() {
    let _alone = alone();
    let presenter = FramePresenter::new();
    presenter.set_display_fps(120);
    let started = Picture::new(&presenter);
    let never = Picture::new(&presenter);
    let buffers: Vec<_> = (0..24).map(|number| pixel_buffer(160, 90, kCVPixelFormatType_32BGRA, number)).collect();
    let others: Vec<_> = (0..24).map(|number| pixel_buffer(160, 90, kCVPixelFormatType_32BGRA, number)).collect();
    // Frames of a motion, all arriving at once.
    let burst = |surface: &Surface, buffers: &[PixelBuffer], capture_base: u64| {
        for (number, buffer) in buffers.iter().enumerate() {
            surface.enqueue(frame(buffer, capture_base + number as u64 * 16_667, false));
        }
    };
    // How many of some buffers anything but the test still has.
    let held = |buffers: &[PixelBuffer]| buffers.iter().filter(|buffer| references(buffer) > 1).count();
    started.surface.start();

    // A surface that was never started: what it is given is dropped there and then.
    let start = Clock::now() + 0.02;
    for (number, (buffer, other)) in buffers.iter().zip(&others).take(12).enumerate() {
        sleep_until(start + number as f64 / 60.0);
        started.surface.enqueue(frame(buffer, 1_000_000 + number as u64 * 16_667, false));
        never.surface.enqueue(frame(other, 1_000_000 + number as u64 * 16_667, false));
        assert_eq!(references(other), 1, "a frame given to a surface that is not started is dropped");
    }
    sleep(0.15);
    assert!(started.count() >= 10, "{} of 12 presented", started.count());
    assert_eq!(never.count(), 0);
    assert_eq!(never.surface.pacing(), Default::default());

    // Stopped with frames waiting: they are forgotten. (The presenting thread may have taken one
    // already; that one is still shown, and the layer keeps it.)
    let before = started.count();
    burst(&started.surface, &buffers[12..18], 1_200_000);
    started.surface.stop();
    started.surface.stop();
    sleep(0.1);
    let after = started.count();
    assert!(after <= before + 1, "{} frames presented after stopping", after - before);
    assert!(held(&buffers[12..18]) <= after - before, "{} frames are still held after stopping", held(&buffers[12..18]));

    // And what it is given while stopped is dropped.
    burst(&started.surface, &buffers[18..24], 1_300_000);
    assert_eq!(held(&buffers[18..24]), 0);
    sleep(0.1);
    assert_eq!(started.count(), after);

    // Started again, it shows what it is given from then on. So does the other, started at last.
    started.surface.start();
    never.surface.start();
    started.surface.enqueue(frame(&buffers[0], 60_000_000, false));
    never.surface.enqueue(frame(&others[0], 60_000_000, false));
    assert!(wait_for(0.5, || started.count() == after + 1 && never.count() == 1));
    assert_eq!(micros(started.shown()[after].0.capture), 60_000_000.0);

    // A surface that is dropped lets go of what was waiting on it (all but a frame the presenting
    // thread had taken already).
    burst(&never.surface, &others[1..6], 60_016_667);
    let Picture { surface, shown, .. } = never;
    drop(surface);
    sleep(0.1);
    let more = shown.lock().unwrap().len() - 1;
    assert!(more <= 1, "{more} frames presented on a surface that is gone");
    assert!(held(&others[1..6]) <= more, "{} frames are still held by a surface that is gone", held(&others[1..6]));

    drop(started);
    drop(presenter);
    ended_cleanly();
}

#[test]
fn the_thread_sleeps_when_idle_and_wakes_for_a_frame() {
    let _alone = alone();
    let presenter = FramePresenter::new();
    presenter.set_display_fps(120);
    let picture = Picture::new(&presenter);
    let buffer = pixel_buffer(160, 90, kCVPixelFormatType_32BGRA, 0);
    let still_for = |seconds: f64| {
        let before = presenter.wakeups();
        sleep(seconds);
        presenter.wakeups() == before
    };
    // One appointment for each refresh since `since`, when it had kept `before` of them.
    let kept_since = |since: f64, before: u64| {
        let (kept, refreshes) = ((presenter.wakeups() - before) as f64, (Clock::now() - since) * 120.0);
        assert!((kept - refreshes).abs() <= 3.0, "{kept} appointments in {refreshes} refreshes");
    };

    // No surface started: no thread at all.
    picture.surface.enqueue(frame(&buffer, 1_000_000, false));
    sleep(0.1);
    assert_eq!(presenter.wakeups(), 0);
    assert_eq!(presenting_threads().len(), 0);

    // Started: an appointment every refresh for a second, in case frames are coming, then none.
    let started = Clock::now();
    picture.surface.start();
    sleep(0.5);
    kept_since(started, 0);
    sleep(0.9);
    let asleep = presenter.wakeups();
    assert!((115..=125).contains(&asleep), "{asleep} appointments before going to sleep");
    assert!(still_for(0.4), "the thread kept waking with nothing to show and nothing coming");
    assert_eq!(picture.count(), 0);

    // A frame wakes it: shown at the next refresh, and appointments are kept for another second.
    let arrived = Clock::now();
    picture.surface.enqueue(frame(&buffer, 2_000_000, false));
    assert!(wait_for(0.5, || picture.count() == 1), "a frame did not wake the thread");
    let (presented, at) = picture.shown()[0];
    assert!(presented.waited < 0.010, "waited {} µs for the first refresh after it arrived", micros(presented.waited));
    assert!(at - arrived < 0.030, "presented {} µs after it arrived", micros(at - arrived));
    sleep(0.5);
    kept_since(arrived, asleep);
    sleep(0.7);
    assert!(still_for(0.4), "the thread did not go back to sleep");

    // Starting another surface wakes it; with every surface stopped it sleeps at once.
    let other = Picture::new(&presenter);
    let (before, started) = (presenter.wakeups(), Clock::now());
    other.surface.start();
    sleep(0.2);
    kept_since(started, before);
    other.surface.stop();
    sleep(0.02);
    assert!(still_for(0.3), "the thread kept waking with no surface started");
    // Nothing given to a stopped surface wakes it, and nor does a surface going away.
    other.surface.enqueue(frame(&buffer, 3_000_000, false));
    drop(other);
    assert!(still_for(0.2));
    assert_eq!(presenting_threads().len(), 1);

    // Asleep when the last of it goes: it ends all the same.
    drop(picture);
    drop(presenter);
    ended_cleanly();
}

#[test]
fn dropping_everything_ends_cleanly() {
    let _alone = alone();
    let buffers: Vec<_> = (0..12).map(|number| pixel_buffer(160, 90, kCVPixelFormatType_32BGRA, number)).collect();
    for presenter_first in [false, true] {
        for asleep in [false, true] {
            let presenter = FramePresenter::new();
            presenter.set_display_fps(120);
            let pictures = [Picture::new(&presenter), Picture::new(&presenter)];
            let reports: Vec<_> = pictures.iter().map(|picture| picture.shown.clone()).collect();
            for picture in &pictures {
                picture.surface.start();
                for (number, buffer) in buffers.iter().enumerate() {
                    picture.surface.enqueue(frame(buffer, 1_000_000 + number as u64 * 16_667, false));
                }
            }
            sleep(if asleep { 1.3 } else { 0.03 });
            assert_eq!(presenting_threads().len(), 1);

            let [first, second] = pictures;
            if presenter_first {
                // The surfaces keep it going by themselves.
                drop(presenter);
                let before = second.count();
                second.surface.enqueue(frame(&buffers[0], 60_000_000, false));
                assert!(wait_for(0.5, || second.count() > before), "a surface alone is still presented to");
                assert_eq!(presenting_threads().len(), 1);
                drop(first);
                drop(second);
            } else {
                drop(first);
                assert_eq!(presenting_threads().len(), 1);
                drop(second);
                sleep(0.05);
                assert_eq!(presenting_threads().len(), 1, "the presenter alone keeps its thread");
                drop(presenter);
            }
            assert!(no_presenting_thread_soon(), "the presenting thread outlived everything (presenter first: {presenter_first}, asleep: {asleep})");
            // Nothing is left holding the callbacks, or the frames that were waiting.
            assert!(wait_for(0.5, || reports.iter().all(|report| Arc::strong_count(report) == 1)));
            let held = buffers.iter().filter(|buffer| references(buffer) > 1).count();
            assert!(held <= 2, "{held} frames are still held with everything gone");
        }
    }
    ended_cleanly();
}
