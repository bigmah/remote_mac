//! Putting decoded frames on the screen: one per refresh of the display, chosen by a `FramePacer`.
//! (Port of `App/Sources/Viewer/FramePresenter.swift`, made to serve any number of pictures from
//! one presenting thread.)
//!
//! What makes motion look smooth is which refresh each frame lands in. Once per refresh the window
//! server puts the screen together from whatever it has been handed by then. Frames handed over as
//! they come off the network fall on either side of that moment more or less at random: two land
//! in one refresh (the first is never seen) and none in the next (the frame before is shown
//! twice). At 120 frames a second over Wi-Fi that happened many times a second, while every count
//! of frames "displayed" looked perfect.
//!
//! So frames are handed over by appointment. A thread wakes shortly before each refresh, asks each
//! picture's pacer which frame's turn it is, and gives that picture's layer that one frame and no
//! other. Measured with a screen capture reading back numbered frames: handed over anywhere from
//! 0.2 to 6 ms before a refresh, every frame is up for exactly one refresh, provided the
//! appointment itself is kept — which an ordinary thread does not (its timed waits come back
//! 2–4 ms late), and a real-time one does (to within 0.05 ms).
//!
//! The other ways of doing this were measured too. A Metal layer driven by `CAMetalDisplayLink`
//! is as even, and reports when each frame reached the glass, but takes four refreshes to get it
//! there where this takes two; a Metal layer presenting in step with the display takes three or
//! four.
//!
//! The Swift app has a presenter, and with it a real-time thread, for every remote screen. Here
//! the pictures are all in one window, on one display, so their appointments are the same ones:
//! [`FramePresenter`] keeps them, on one thread, for every [`Surface`] made from it.

use std::cell::UnsafeCell;
use std::ffi::c_void;
use std::marker::PhantomData;
use std::ops::{Deref, DerefMut};
use std::ptr::{self, NonNull};
use std::sync::{Arc, OnceLock};

use dispatch2::{DispatchRetained, DispatchSemaphore, DispatchTime};
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::ProtocolObject;
use objc2_app_kit::NSColor;
use objc2_av_foundation::{AVLayerVideoGravityResize, AVQueuedSampleBufferRendering, AVQueuedSampleBufferRenderingStatus, AVSampleBufferDisplayLayer};
use objc2_core_foundation::{CFMutableDictionary, CFRetained, kCFBooleanTrue};
use objc2_core_media::{
    CMClock, CMFormatDescription, CMSampleBuffer, CMSampleTimingInfo, CMVideoFormatDescriptionCreateForImageBuffer, CMVideoFormatDescriptionMatchesImageBuffer,
    kCMSampleAttachmentKey_DisplayImmediately, kCMTimeInvalid,
};
use objc2_foundation::{NSDictionary, NSNull, ns_string};
use objc2_quartz_core::CAAction;
use remotemac_core::{Clock, FramePacer, PacerSettings, PacerStats, Shown};

use crate::codec::DecodedFrame;

/// One frame handed to the screen.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Presented {
    /// When it was captured, on the host's clock (seconds).
    pub capture: f64,
    /// When it reaches the glass, on this Mac's clock (seconds): the second refresh after the one
    /// it was handed over before.
    pub glass: f64,
    pub still: bool,
    /// Part of a motion and held to the pacer's schedule (see `FramePacer`).
    pub paced: bool,
    /// How long it waited between being decoded and being handed over (seconds).
    pub waited: f64,
    pub decode_millis: f64,
    pub width: usize,
    pub height: usize,
    /// The time between refreshes of the display it was shown on (seconds).
    pub refresh_period: f64,
}

/// How long before a refresh the frame for it is handed over. The window server takes what it has
/// about half a millisecond after the refresh; this leaves two milliseconds in hand, and anything
/// decoded up to this moment still makes it.
pub const HAND_OVER_LEAD: f64 = 0.0015;
/// Refreshes between the one a frame is handed over before and the one that lights it: the window
/// server composes the screen during the first and the display shows it at the second.
pub const REFRESHES_TO_GLASS: f64 = 2.0;

/// Keeps the appointments with the display's refreshes: one real-time thread, which before each
/// refresh hands every [`Surface`] the frame whose turn it is. The thread runs while a surface is
/// started, and sleeps while none of them has anything to show or coming.
pub struct FramePresenter {
    shared: Arc<Shared>,
}

/// What the presenter, its surfaces and the presenting thread have between them.
struct Shared {
    state: UnfairLock<State>,
    /// Signalled, once, by whoever finds the presenting thread asleep and has something for it.
    wake: DispatchRetained<DispatchSemaphore>,
}

/// Guarded by the lock.
struct State {
    /// In the order they were made.
    surfaces: Vec<Queue>,
    last_id: u64,
    /// The presenting thread is waiting to be woken.
    asleep: bool,
    /// There is a presenting thread (from the first time a surface is started).
    running: bool,
    /// The presenter and all its surfaces are gone: the presenting thread is to end.
    closed: bool,
    // The display's refreshes, as told by the view's display link.
    refresh_at: f64,
    refresh_period: f64,
    fallback_period: f64,
    punctuality: Punctuality,
}

/// The part of a surface that the lock guards: what is waiting to be shown on it.
struct Queue {
    id: u64,
    pacer: FramePacer<DecodedFrame>,
    last_arrival: f64,
    started: bool,
    picture: Arc<Picture>,
}

/// The part of a surface that the presenting thread works on without the lock.
struct Picture {
    layer: Layer,
    /// Presenting thread only: nobody ever waits for this lock.
    format: UnfairLock<Option<CFRetained<CMFormatDescription>>>,
    on_presented: Box<dyn Fn(Presented) + Send + Sync>,
    on_layer_failed: Box<dyn Fn() + Send + Sync>,
}

struct Layer(Retained<AVSampleBufferDisplayLayer>);

// SAFETY: the layer is made on the main thread and only handed out there (`Surface::layer`): that
// is where a view hosts it, and where everything about it as a `CALayer` is done. Off the main
// thread the one thing done with it is to ask for its `sampleBufferRenderer` and enqueue to that,
// and only the presenting thread does so: the renderer is what AVFoundation provides for
// enqueueing from a background thread. Retaining and releasing are atomic.
unsafe impl Send for Layer {}
unsafe impl Sync for Layer {}

/// How the presenting thread has kept its appointments. (For tests and measurements.)
#[doc(hidden)]
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Punctuality {
    /// Appointments it has woken for.
    pub wakeups: u64,
    /// How long after the appointed moment it woke: all of them added up, and the worst (seconds).
    pub late_total: f64,
    pub late_max: f64,
}

impl FramePresenter {
    pub fn new() -> Arc<Self> {
        let state = State {
            surfaces: Vec::new(),
            last_id: 0,
            asleep: false,
            running: false,
            closed: false,
            refresh_at: 0.0,
            refresh_period: 0.0,
            fallback_period: 1.0 / 60.0,
            punctuality: Punctuality::default(),
        };
        Arc::new(Self { shared: Arc::new(Shared { state: UnfairLock::new(state), wake: DispatchSemaphore::new(0) }) })
    }

    /// How often the screen refreshes, for as long as the display itself has not said (see
    /// [`refresh`](Self::refresh)). Any thread.
    pub fn set_display_fps(&self, fps: usize) {
        self.shared.state.lock().fallback_period = 1.0 / fps.clamp(30, 240) as f64;
    }

    /// The display refreshed at `timestamp` and will next at `target` (a display link's two
    /// times, seconds on `remotemac_core::Clock`'s scale). The refreshes between calls are worked
    /// out from the last one heard of, so it does not matter if the thread the link runs on is
    /// held up. Any thread.
    pub fn refresh(&self, timestamp: f64, target: f64) {
        let period = target - timestamp;
        if !(period > 1.0 / 500.0 && period < 1.0 / 20.0) {
            return;
        }
        let mut state = self.shared.state.lock();
        state.refresh_at = target;
        state.refresh_period = period;
    }

    /// A new picture: a layer and the pacer that decides what it shows at each refresh.
    /// `on_presented` is called on the presenting thread for every frame handed to the screen,
    /// in order: it must be quick, and must not block. `on_layer_failed`: the layer stopped
    /// taking frames and was reset — the next frame has to be a keyframe.
    ///
    /// Call on the main thread (it makes a layer).
    pub fn surface(self: &Arc<Self>, on_presented: impl Fn(Presented) + Send + Sync + 'static, on_layer_failed: impl Fn() + Send + Sync + 'static) -> Surface {
        let picture = Arc::new(Picture {
            layer: Layer(new_layer()),
            format: UnfairLock::new(None),
            on_presented: Box::new(on_presented),
            on_layer_failed: Box::new(on_layer_failed),
        });
        let pacer = FramePacer::new(PacerSettings::default());
        let mut state = self.shared.state.lock();
        state.last_id += 1;
        let id = state.last_id;
        state.surfaces.push(Queue { id, pacer, last_arrival: Clock::now(), started: false, picture: picture.clone() });
        drop(state);
        Surface { presenter: self.clone(), id, picture }
    }

    /// How many appointments the presenting thread has woken for: it stops going up while the
    /// thread sleeps.
    #[doc(hidden)]
    pub fn wakeups(&self) -> u64 {
        self.punctuality().wakeups
    }

    #[doc(hidden)]
    pub fn punctuality(&self) -> Punctuality {
        self.shared.state.lock().punctuality
    }
}

impl Drop for FramePresenter {
    fn drop(&mut self) {
        // Every surface holds the presenter, so they are gone too: nothing is left for the
        // presenting thread to wait for.
        let wake_up = {
            let mut state = self.shared.state.lock();
            state.closed = true;
            std::mem::take(&mut state.asleep)
        };
        if wake_up {
            self.shared.wake.signal();
        }
    }
}

/// One picture on the screen. Dropping it stops it.
pub struct Surface {
    presenter: Arc<FramePresenter>,
    id: u64,
    picture: Arc<Picture>,
}

impl Surface {
    /// The layer the picture appears in: for a view to host. (Main thread.)
    pub fn layer(&self) -> Retained<AVSampleBufferDisplayLayer> {
        self.picture.layer.0.clone()
    }

    /// Hold frames to an even schedule (see `FramePacer`), or show each at the first refresh
    /// after it arrives. Any thread.
    pub fn set_smooth(&self, smooth: bool) {
        let mut state = self.presenter.shared.state.lock();
        let Some(queue) = state.queue(self.id) else { return };
        if queue.pacer.settings.smooth == smooth {
            return;
        }
        queue.pacer.settings.smooth = smooth;
        queue.pacer.reset();
    }

    /// A frame has been decoded. Called on the decoder's thread, in order. Frames given to a
    /// surface that is not started are dropped.
    pub fn enqueue(&self, frame: DecodedFrame) {
        let shared = &self.presenter.shared;
        let now = Clock::now();
        let wake_up = {
            let mut state = shared.state.lock();
            let Some(queue) = state.queue(self.id).filter(|queue| queue.started) else { return };
            let (capture, still) = (frame.capture_time_micros as f64 / 1e6, frame.still);
            queue.pacer.push(frame, capture, now, still);
            queue.last_arrival = now;
            std::mem::take(&mut state.asleep)
        };
        if wake_up {
            shared.wake.signal();
        }
    }

    /// Start showing what is enqueued. Any thread.
    pub fn start(&self) {
        let shared = &self.presenter.shared;
        let (first, wake_up) = {
            let mut state = shared.state.lock();
            let Some(queue) = state.queue(self.id).filter(|queue| !queue.started) else { return };
            queue.started = true;
            queue.last_arrival = Clock::now();
            let first = !std::mem::replace(&mut state.running, true);
            (first, std::mem::take(&mut state.asleep))
        };
        if first {
            let shared = shared.clone();
            std::thread::Builder::new().name("remotemac.viewer.present".to_string()).spawn(move || shared.present()).expect("a presenting thread");
        } else if wake_up {
            shared.wake.signal();
        }
    }

    /// Stop, and forget the frames that are waiting. The layer keeps the last picture. Any thread.
    /// (A frame the presenting thread has already taken is still handed over, and reported.)
    pub fn stop(&self) {
        let mut state = self.presenter.shared.state.lock();
        let Some(queue) = state.queue(self.id).filter(|queue| queue.started) else { return };
        queue.started = false;
        queue.pacer.reset();
        // The presenting thread is left as it is: asleep, it has no reason to wake; awake, it
        // finds out at its next appointment whether any other surface still needs it.
    }

    /// What the pacer has done with the frames so far. Any thread.
    pub fn pacing(&self) -> PacerStats {
        let mut state = self.presenter.shared.state.lock();
        state.queue(self.id).map(|queue| queue.pacer.stats()).unwrap_or_default()
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        let queue = {
            let mut state = self.presenter.shared.state.lock();
            state.surfaces.iter().position(|queue| queue.id == self.id).map(|index| state.surfaces.remove(index))
        };
        // The frames that were waiting go here, not under the lock.
        drop(queue);
    }
}

impl State {
    fn queue(&mut self, id: u64) -> Option<&mut Queue> {
        self.surfaces.iter_mut().find(|queue| queue.id == id)
    }
}

const _: () = {
    const fn shared_between_threads<T: Send + Sync>() {}
    shared_between_threads::<FramePresenter>();
    shared_between_threads::<Surface>();
};

/// A layer as the Swift presenter sets its own up.
fn new_layer() -> Retained<AVSampleBufferDisplayLayer> {
    // SAFETY: making a layer has no preconditions.
    let layer = unsafe { AVSampleBufferDisplayLayer::new() };
    // SAFETY: a constant of AVFoundation's, there for as long as the framework is loaded.
    if let Some(gravity) = unsafe { AVLayerVideoGravityResize } {
        // SAFETY: the layer is valid and nothing else has it yet.
        unsafe { layer.setVideoGravity(gravity) };
    }
    layer.setOpaque(true);
    layer.setBackgroundColor(Some(&NSColor::blackColor().CGColor()));
    // No implicit animations: the picture must follow its frame exactly when the window is resized.
    let null = NSNull::null();
    let no_action: &ProtocolObject<dyn CAAction> = ProtocolObject::from_ref(&*null);
    let keys = [ns_string!("bounds"), ns_string!("position"), ns_string!("contents"), ns_string!("contentsScale"), ns_string!("frame")];
    layer.setActions(Some(&NSDictionary::from_slices(&keys, &[no_action; 5])));
    layer
}

// ------------------------------------------------------------ every refresh (presenting thread)

enum Next {
    Stop,
    Sleep,
    Slot { refresh: f64, period: f64 },
}

impl Shared {
    /// The presenting thread: waits for each appointment and keeps it, until the presenter and
    /// its surfaces are gone.
    fn present(&self) {
        make_current_thread_real_time();
        let lead = HAND_OVER_LEAD;
        let mut last_slot = 0.0f64;
        // The frames taken at one appointment, on their way to their layers. Kept from one
        // appointment to the next, so that nothing is allocated for it at each.
        let mut taken: Vec<(Arc<Picture>, Shown<DecodedFrame>)> = Vec::new();
        loop {
            let (next, surfaces) = {
                let mut state = self.state.lock();
                let now = Clock::now();
                let next = if state.closed {
                    Next::Stop
                } else if state.surfaces.iter().all(|queue| !queue.started || (queue.pacer.is_empty() && now - queue.last_arrival > 1.0)) {
                    // Nothing to show and nothing coming: no need to wake a hundred times a second.
                    state.asleep = true;
                    Next::Sleep
                } else {
                    let known = state.refresh_period > 0.0;
                    let period = if known { state.refresh_period } else { state.fallback_period };
                    let origin = if known { state.refresh_at } else { 0.0 };
                    let mut refresh = origin + ((now + lead - origin) / period).ceil() * period;
                    // The display's account of its refreshes shifts by microseconds from one report
                    // to the next: never keep two appointments for one refresh.
                    if refresh < last_slot + period * 0.5 {
                        refresh += period;
                    }
                    Next::Slot { refresh, period }
                };
                (next, state.surfaces.len())
            };
            // Room for a frame from each (there already, unless there are more surfaces than there
            // have ever been): made now, not in the moments before the refresh.
            taken.reserve(surfaces);
            match next {
                Next::Stop => return,
                Next::Sleep => {
                    self.wake.wait(DispatchTime::FOREVER);
                }
                Next::Slot { mut refresh, period } => {
                    last_slot = refresh;
                    wait_until(refresh - lead);
                    let now = Clock::now();
                    let late = (now - (refresh - lead)).max(0.0);
                    // Held up past the moment (the Mac was asleep, say)? Then it is a later refresh's turn.
                    if now > refresh {
                        refresh += ((now - refresh) / period).ceil() * period;
                    }
                    let glass = refresh + REFRESHES_TO_GLASS * period;
                    {
                        let mut state = self.state.lock();
                        state.punctuality.wakeups += 1;
                        state.punctuality.late_total += late;
                        state.punctuality.late_max = state.punctuality.late_max.max(late);
                        for queue in state.surfaces.iter_mut().filter(|queue| queue.started) {
                            if let Some(frame) = queue.pacer.take(glass, now, period) {
                                taken.push((queue.picture.clone(), frame));
                            }
                        }
                    }
                    if taken.is_empty() {
                        continue;
                    }
                    // This thread has no autorelease pool of its own: whatever AVFoundation
                    // autoreleases while taking the frames goes with this one.
                    autoreleasepool(|_| {
                        for (picture, frame) in taken.drain(..) {
                            if !picture.hand_over(&frame.payload) {
                                continue;
                            }
                            (picture.on_presented)(Presented {
                                capture: frame.capture,
                                glass,
                                still: frame.still,
                                paced: frame.paced,
                                waited: frame.waited,
                                decode_millis: frame.payload.decode_millis,
                                width: frame.payload.pixel_buffer.width(),
                                height: frame.payload.pixel_buffer.height(),
                                refresh_period: period,
                            });
                        }
                    });
                }
            }
        }
    }
}

impl Picture {
    /// Gives the layer one frame, to show at the next refresh. Presenting thread only.
    fn hand_over(&self, frame: &DecodedFrame) -> bool {
        let buffer = frame.pixel_buffer.as_cv();
        let mut format = self.format.lock();
        // SAFETY: both are valid, live objects.
        if !format.as_deref().is_some_and(|format| unsafe { CMVideoFormatDescriptionMatchesImageBuffer(format, buffer) }) {
            let mut description: *const CMFormatDescription = ptr::null();
            // SAFETY: `description` is a valid place to put the new description.
            unsafe { CMVideoFormatDescriptionCreateForImageBuffer(None, buffer, NonNull::from(&mut description)) };
            // SAFETY: a description that was made is ours to release (the Create rule).
            *format = NonNull::new(description.cast_mut()).map(|description| unsafe { CFRetained::from_raw(description) });
        }
        let Some(format) = format.as_deref() else { return false };
        // SAFETY: a constant of Core Media's.
        let invalid = unsafe { kCMTimeInvalid };
        // SAFETY: the host time clock always exists, and reading it has no preconditions.
        let now = unsafe { CMClock::host_time_clock().time() };
        let mut timing = CMSampleTimingInfo { duration: invalid, presentationTimeStamp: now, decodeTimeStamp: invalid };
        let mut sample: *mut CMSampleBuffer = ptr::null_mut();
        // SAFETY: the buffer and the format are valid, `timing` and `sample` are valid places to
        // read from and write to, and the data being ready, no callback is given.
        let status = unsafe {
            CMSampleBuffer::create_for_image_buffer(None, buffer, true, None, ptr::null_mut(), format, NonNull::from(&mut timing), NonNull::from(&mut sample))
        };
        let Some(sample) = NonNull::new(sample).filter(|_| status == 0) else { return false };
        // SAFETY: made just above, and ours to release (the Create rule).
        let sample = unsafe { CFRetained::from_raw(sample) };
        // The layer is not to do any timing of its own: this frame, at the next refresh.
        // SAFETY: `sample` is valid.
        if let Some(attachments) = unsafe { sample.sample_attachments_array(true) }
            && attachments.count() > 0
        {
            // SAFETY: the array holds one mutable dictionary for each sample in the buffer
            // (CMSampleBuffer.h), kept alive by the buffer; the key and the value are constants.
            unsafe {
                let dictionary = attachments.value_at_index(0).cast::<CFMutableDictionary>();
                let key: *const c_void = ptr::from_ref(kCMSampleAttachmentKey_DisplayImmediately).cast();
                let value: *const c_void = kCFBooleanTrue.map_or(ptr::null(), |yes| ptr::from_ref(yes).cast());
                CFMutableDictionary::set_value(dictionary.as_ref(), key, value);
            }
        }
        // SAFETY: the renderer is there to be enqueued to from a thread like this one, and this
        // is the only thread that uses it (see `Layer`).
        unsafe {
            let renderer = self.layer.0.sampleBufferRenderer();
            if renderer.status() == AVQueuedSampleBufferRenderingStatus::Failed {
                renderer.flush();
                (self.on_layer_failed)();
            }
            renderer.enqueueSampleBuffer(&sample);
        }
        true
    }
}

// ------------------------------------------------------------ keeping time

#[repr(C)]
struct MachTimebaseInfo {
    numer: u32,
    denom: u32,
}

/// `QOS_CLASS_USER_INTERACTIVE` (sys/qos.h).
const QOS_CLASS_USER_INTERACTIVE: libc::c_uint = 0x21;

unsafe extern "C" {
    fn mach_timebase_info(info: *mut MachTimebaseInfo) -> libc::kern_return_t;
    fn mach_wait_until(deadline: u64) -> libc::kern_return_t;
    fn pthread_set_qos_class_self_np(qos_class: libc::c_uint, relative_priority: libc::c_int) -> libc::c_int;
}

/// How many of `mach_absolute_time`'s ticks there are in a second.
fn ticks_per_second() -> f64 {
    static TICKS: OnceLock<f64> = OnceLock::new();
    *TICKS.get_or_init(|| {
        let mut timebase = MachTimebaseInfo { numer: 0, denom: 0 };
        // SAFETY: `timebase` is a valid place to write the two numbers to.
        unsafe { mach_timebase_info(&mut timebase) };
        1e9 * timebase.denom as f64 / timebase.numer as f64
    })
}

/// Sleeps until `time` on `Clock`'s scale.
fn wait_until(time: f64) {
    // SAFETY: no pointers; a deadline that has passed returns at once.
    unsafe { mach_wait_until((time.max(0.0) * ticks_per_second()) as u64) };
}

/// Timed waits on an ordinary thread come back milliseconds late, which is the whole margin this
/// has to work with. A real-time thread's are honoured to within tens of microseconds; in return
/// it promises to want very little of the processor (half a millisecond per refresh at most; a
/// frame takes a fraction of that to hand over).
fn make_current_thread_real_time() {
    // What the thread is until it is real-time, and what it stays if it cannot be.
    // SAFETY: no pointers; it concerns the calling thread only.
    unsafe { pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0) };
    let ticks = ticks_per_second();
    let mut policy = libc::thread_time_constraint_policy_data_t {
        period: (ticks / 120.0) as u32,
        computation: (ticks * 0.0005) as u32,
        constraint: (ticks * 0.0015) as u32,
        preemptible: 1,
    };
    // SAFETY: the policy is a valid `thread_time_constraint_policy` of the size given, and the
    // thread it is set for is this one.
    let result = unsafe {
        libc::thread_policy_set(
            libc::pthread_mach_thread_np(libc::pthread_self()),
            libc::THREAD_TIME_CONSTRAINT_POLICY as libc::thread_policy_flavor_t,
            (&raw mut policy).cast(),
            libc::THREAD_TIME_CONSTRAINT_POLICY_COUNT,
        )
    };
    if result != libc::KERN_SUCCESS {
        remotemac_core::error!("could not make the presenting thread real-time ({result}): frames may be shown unevenly");
    }
}

// ------------------------------------------------------------ the lock

/// A lock for things held only for a moment (an `os_unfair_lock`, as in the Swift). Whoever holds
/// it is lent the priority of whoever waits for it, so a real-time thread can share it with
/// ordinary ones without being left waiting for one of them to get its turn at the processor.
/// It cannot be taken twice by one thread: nothing is ever called back with it held.
struct UnfairLock<T> {
    lock: UnsafeCell<libc::os_unfair_lock>,
    value: UnsafeCell<T>,
}

// SAFETY: the value is reached only through `Locked`, of which the lock allows one at a time.
unsafe impl<T: Send> Send for UnfairLock<T> {}
unsafe impl<T: Send> Sync for UnfairLock<T> {}

impl<T> UnfairLock<T> {
    fn new(value: T) -> Self {
        Self { lock: UnsafeCell::new(libc::OS_UNFAIR_LOCK_INIT), value: UnsafeCell::new(value) }
    }

    fn lock(&self) -> Locked<'_, T> {
        // SAFETY: the lock is initialised, and cannot move or go away while `self` is borrowed.
        unsafe { libc::os_unfair_lock_lock(self.lock.get()) };
        Locked { lock: self, same_thread: PhantomData }
    }
}

/// The lock, held: let go of when dropped, which has to be on the thread that took it.
struct Locked<'a, T> {
    lock: &'a UnfairLock<T>,
    same_thread: PhantomData<*mut ()>,
}

impl<T> Deref for Locked<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: the lock is held, so nothing else has the value.
        unsafe { &*self.lock.value.get() }
    }
}

impl<T> DerefMut for Locked<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: the lock is held, so nothing else has the value.
        unsafe { &mut *self.lock.value.get() }
    }
}

impl<T> Drop for Locked<'_, T> {
    fn drop(&mut self) {
        // SAFETY: this thread took the lock (`Locked` cannot be sent to another) and holds it.
        unsafe { libc::os_unfair_lock_unlock(self.lock.lock.get()) };
    }
}
