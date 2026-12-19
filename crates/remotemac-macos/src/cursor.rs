//! Watching the host's pointer change shape, so that a viewer can draw it itself.
//! (Port of `CursorMonitor` in `App/Sources/Host/InputInjector.swift`.)

use std::collections::HashSet;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr::{self, NonNull};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use block2::RcBlock;
use objc2::AnyThread;
use objc2::rc::{Retained, autoreleasepool};
use objc2_app_kit::{NSBitmapImageFileType, NSBitmapImageRep, NSCursor};
use objc2_foundation::{NSData, NSDictionary, NSRunLoop, NSRunLoopCommonModes, NSTimer};
use remotemac_core::CursorShape;

use crate::util::on_main;

/// `CGSCurrentCursorSeed`, which the window server's client library does not declare.
type SeedFunction = unsafe extern "C" fn() -> i32;

pub struct CursorMonitor {
    inner: Arc<Inner>,
}

struct Inner {
    seed: Option<SeedFunction>,
    /// Everything in it is touched on the main thread only: the lock is there for `Sync`, and is
    /// not held while `on_shape` is called.
    state: Mutex<State>,
}

struct State {
    timer: Option<Retained<NSTimer>>,
    last_seed: i32,
    last_id: u64,
    sent_ids: HashSet<u64>,
    on_shape: Option<Arc<dyn Fn(CursorShape) + Send>>,
}

// SAFETY: the timer is made, scheduled, invalidated and let go of on the main thread, and what
// is called with a shape is put here, cloned, called and let go of there: `start` and `stop` hop
// to it before they touch any of this, and dropping the monitor is a `stop`. Nothing else in it
// minds which thread it is on.
unsafe impl Send for State {}

impl CursorMonitor {
    pub fn new() -> Self {
        // The window server bumps this counter whenever the cursor image changes. It is a cheap
        // way to avoid re-reading the image 60×/s. If the symbol ever disappears we just poll.
        // SAFETY: looks a name up in what the process has loaded; a null answer is "not there".
        let symbol =
            unsafe { libc::dlsym(libc::dlopen(ptr::null(), libc::RTLD_NOW), c"CGSCurrentCursorSeed".as_ptr()) };
        // SAFETY: the symbol by that name is a C function that takes nothing and returns a 32-bit
        // integer; a function pointer is the size of the data pointer `dlsym` returns.
        let seed =
            (!symbol.is_null()).then(|| unsafe { std::mem::transmute::<*mut libc::c_void, SeedFunction>(symbol) });
        Self {
            inner: Arc::new(Inner {
                seed,
                state: Mutex::new(State {
                    timer: None,
                    last_seed: -1,
                    last_id: 0,
                    sent_ids: HashSet::new(),
                    on_shape: None,
                }),
            }),
        }
    }

    /// Whether this system says what its pointer looks like.
    ///
    /// (Whether the system still lets us read the cursor image at all.)
    pub fn is_supported() -> bool {
        autoreleasepool(|_| current_system_cursor().is_some())
    }

    /// Start watching. `on_shape` is called (on the main thread) with the pointer's shape now,
    /// and again whenever it changes. May be called from any thread.
    ///
    /// (It takes effect when the main thread next runs what it has been given, after whatever
    /// `start` and `stop` came before it.)
    pub fn start(&self, on_shape: impl Fn(CursorShape) + Send + 'static) {
        let inner = self.inner.clone();
        on_main(move || contained(|| autoreleasepool(|_| inner.start(Arc::new(on_shape)))));
    }

    /// Say what the pointer looks like now as if nothing had been said yet, picture and all:
    /// whoever is told was not listening before, or may not have kept what it was told. Nothing
    /// if not watching. May be called from any thread.
    pub fn announce(&self) {
        let inner = self.inner.clone();
        on_main(move || contained(|| autoreleasepool(|_| inner.announce())));
    }

    /// Stop watching. May be called from any thread.
    pub fn stop(&self) {
        let inner = self.inner.clone();
        on_main(move || contained(|| inner.stop()));
    }
}

impl Default for CursorMonitor {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for CursorMonitor {
    fn drop(&mut self) {
        // A timer that nobody can stop any more would fire for good.
        self.stop();
    }
}

const _: () = {
    const fn send_and_sync<T: Send + Sync>() {}
    send_and_sync::<CursorMonitor>();
};

impl Inner {
    /// On the main thread.
    fn start(self: &Arc<Self>, on_shape: Arc<dyn Fn(CursorShape) + Send>) {
        self.stop();
        {
            let mut state = lock(&self.state);
            state.sent_ids.clear();
            state.last_seed = -1;
            state.last_id = 0;
            state.on_shape = Some(on_shape);
            let monitor = Arc::downgrade(self);
            let tick = RcBlock::new(move |_timer: NonNull<NSTimer>| {
                if let Some(monitor) = monitor.upgrade() {
                    // A run loop that no app is running does not empty the pool by itself.
                    contained(|| autoreleasepool(|_| monitor.poll()));
                }
            });
            let interval = if self.seed.is_some() { 1.0 / 60.0 } else { 1.0 / 15.0 };
            // SAFETY: the block takes the timer and returns nothing, as the timer calls it; the
            // timer is added to the run loop of the thread this is, in a mode that exists.
            let timer = unsafe {
                let timer = NSTimer::timerWithTimeInterval_repeats_block(interval, true, &tick);
                NSRunLoop::mainRunLoop().addTimer_forMode(&timer, NSRunLoopCommonModes);
                timer
            };
            state.timer = Some(timer);
        }
        self.poll();
    }

    /// On the main thread.
    fn announce(&self) {
        {
            let mut state = lock(&self.state);
            if state.on_shape.is_none() {
                return;
            }
            state.sent_ids.clear();
            state.last_seed = -1;
            state.last_id = 0;
        }
        self.poll();
    }

    /// On the main thread.
    fn stop(&self) {
        let (timer, on_shape) = {
            let mut state = lock(&self.state);
            (state.timer.take(), state.on_shape.take())
        };
        if let Some(timer) = timer {
            timer.invalidate();
        }
        drop(on_shape);
    }

    /// On the main thread.
    fn poll(&self) {
        let (shape, on_shape) = {
            let mut state = lock(&self.state);
            if let Some(seed) = self.seed {
                // SAFETY: a C function of the system's that takes nothing.
                let s = unsafe { seed() };
                if s == state.last_seed {
                    return;
                }
                state.last_seed = s;
            }
            let Some(cursor) = current_system_cursor() else { return };
            let image = cursor.image();
            let size = image.size();
            // Prefer the 2× representation: sharp on Retina viewers, still small.
            let target_width = (size.width * 2.0) as isize;
            let mut rep: Option<Retained<NSBitmapImageRep>> = None;
            for candidate in image.representations().iter() {
                let Ok(candidate) = candidate.downcast::<NSBitmapImageRep>() else { continue };
                let closer = rep.as_ref().is_none_or(|best| {
                    (candidate.pixelsWide() - target_width).abs() < (best.pixelsWide() - target_width).abs()
                });
                if closer {
                    rep = Some(candidate);
                }
            }
            let png = rep.and_then(|rep| png_of(&rep)).or_else(|| {
                let tiff = image.TIFFRepresentation()?;
                let whole = NSBitmapImageRep::initWithData(NSBitmapImageRep::alloc(), &tiff)?;
                png_of(&whole)
            });
            let Some(png) = png else { return };
            let png = png.to_vec();
            let hot_spot = cursor.hotSpot();
            let mut hash: u64 = 14_695_981_039_346_656_037; // FNV-1a
            for &byte in &png {
                hash = (hash ^ u64::from(byte)).wrapping_mul(1_099_511_628_211);
            }
            hash ^= (((hot_spot.x * 16.0) as i64) as u64)
                .wrapping_mul(31)
                .wrapping_add(((hot_spot.y * 16.0) as i64) as u64);
            if hash == state.last_id {
                return;
            }
            state.last_id = hash;
            let first = state.sent_ids.insert(hash);
            let shape = CursorShape {
                id: hash,
                hot_x: hot_spot.x as f32,
                hot_y: hot_spot.y as f32,
                width: size.width as f32,
                height: size.height as f32,
                png: if first { png } else { Vec::new() },
            };
            (shape, state.on_shape.clone())
        };
        if let Some(on_shape) = on_shape {
            on_shape(shape);
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The pointer as the system is showing it now, whichever app set it.
fn current_system_cursor() -> Option<Retained<NSCursor>> {
    // Deprecated in favour of capturing the pointer with the screen, which is just what a viewer
    // that draws the pointer itself is not doing.
    #[allow(deprecated)]
    NSCursor::currentSystemCursor()
}

fn png_of(rep: &NSBitmapImageRep) -> Option<Retained<NSData>> {
    // SAFETY: no properties are given, so none can be of the wrong type for its key.
    unsafe { rep.representationUsingType_properties(NSBitmapImageFileType::PNG, &NSDictionary::new()) }
}

/// Run what the main thread was given. A panic must not unwind into the system code that called.
fn contained(work: impl FnOnce()) {
    if catch_unwind(AssertUnwindSafe(work)).is_err() {
        remotemac_core::error!("cursor monitor: a panic on the main thread");
    }
}
