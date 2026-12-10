//! Capturing a display and the system's sound with ScreenCaptureKit.
//! (Port of `App/Sources/Host/ScreenCapturer.swift`.)
//!
//! Frames are delivered straight from the window server as IOSurface-backed buffers in the
//! encoder's native pixel format, scaled on the GPU to the requested size, and only when
//! something on screen actually changed.

use std::collections::BTreeMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::time::Duration;

use block2::{DynBlock, RcBlock};
use dispatch2::{DispatchQoS, DispatchQueue, DispatchQueueAttr, DispatchRetained};
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::ProtocolObject;
use objc2::{AnyThread, DefinedClass, define_class, msg_send};
use objc2_core_audio_types::{AudioBuffer, AudioBufferList, kAudioFormatFlagIsNonInterleaved};
use objc2_core_foundation::{CFDictionary, CFNumber, CFRetained, CFType};
use objc2_core_graphics::{
    CGDisplayBounds, CGDisplayCopyDisplayMode, CGDisplayMode, CGMainDisplayID, kCGColorSpaceSRGB,
    kCGDisplayStreamYCbCrMatrix_ITU_R_709_2,
};
use objc2_core_media::{
    CMAudioFormatDescriptionGetStreamBasicDescription, CMBlockBuffer, CMSampleBuffer, CMTime, CMTimeFlags,
    kCMSampleBufferFlag_AudioBufferList_Assure16ByteAlignment,
};
use objc2_foundation::{NSArray, NSError, NSObject, NSObjectProtocol, NSString};
use objc2_screen_capture_kit::{
    SCContentFilter, SCDisplay, SCFrameStatus, SCShareableContent, SCStream, SCStreamConfiguration, SCStreamDelegate,
    SCStreamFrameInfoStatus, SCStreamOutput, SCStreamOutputType,
};
use remotemac_core::{AudioWire, Clock};

use crate::{PixelBuffer, Rect};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaptureConfig {
    /// The stream is the display scaled to fit within this many pixels (never enlarged).
    pub max_width: usize,
    pub max_height: usize,
    pub fps: usize,
    pub show_cursor: bool,
    /// `kCVPixelFormatType_…` of the frames delivered.
    pub pixel_format: u32,
    /// Capture the system's sound as well.
    pub audio: bool,
}

/// What is being captured.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Geometry {
    pub display_id: u32,
    /// The display's place in the global display space (points, origin top-left of the main display).
    pub bounds: Rect,
    /// The stream's size in pixels.
    pub stream_width: usize,
    pub stream_height: usize,
    /// How often the display refreshes (Hz).
    pub refresh_rate: f64,
}

/// A block of the system's sound: 48 kHz float samples.
pub enum SystemAudio<'a> {
    /// One slice per channel.
    Planar(&'a [&'a [f32]]),
    /// Stereo, interleaved.
    Interleaved(&'a [f32]),
}

/// Where what is captured goes. Each is called on a thread of the capturer's own.
pub struct CaptureHandlers {
    /// A frame in which something changed, and when it was on the display (µs on
    /// [`remotemac_core::Clock`]).
    pub on_frame: Box<dyn Fn(PixelBuffer, u64) + Send + Sync>,
    pub on_audio: Box<dyn Fn(SystemAudio<'_>) + Send + Sync>,
    /// The capture ended by itself (the display went away, permission was withdrawn): why.
    pub on_stopped: Box<dyn Fn(String) + Send + Sync>,
}

pub struct ScreenCapturer {
    shared: Arc<Shared>,
    /// What the stream hands its frames, its sound and its end to.
    output: Retained<StreamOutput>,
    video_queue: DispatchRetained<DispatchQueue>,
    audio_queue: DispatchRetained<DispatchQueue>,
    /// `start`, `update` and `stop` one at a time: each waits for the system, and the Swift has
    /// its session run them one after another.
    op: Mutex<()>,
}

impl ScreenCapturer {
    pub fn new(handlers: CaptureHandlers) -> Self {
        let shared = Arc::new(Shared {
            handlers,
            geometry: Mutex::new(None),
            state: Mutex::new(State {
                stream: None,
                display: None,
                scale: 1.0,
                config: None,
                applied_interval: INVALID_TIME,
                audio_output: false,
            }),
            delivering: AtomicBool::new(false),
            audio_scratch: Mutex::new(AudioScratch::default()),
            debug: Mutex::new(DebugCounts {
                counts: BTreeMap::new(),
                gaps: BTreeMap::new(),
                last_pts: 0.0,
                since: Clock::now(),
            }),
        });
        let interactive = DispatchQueueAttr::with_qos_class(DispatchQueueAttr::SERIAL, DispatchQoS::UserInteractive, 0);
        Self {
            output: StreamOutput::new(shared.clone()),
            shared,
            video_queue: DispatchQueue::new("remotemac.capture.video", Some(&interactive)),
            audio_queue: DispatchQueue::new("remotemac.capture.audio", Some(&interactive)),
            op: Mutex::new(()),
        }
    }

    /// Start capturing `display_id` (`None`: the main display). Waits until the capture is
    /// running, so not for the main thread. An error says why not (no Screen Recording
    /// permission, no such display).
    pub fn start(&self, config: CaptureConfig, display_id: Option<u32>) -> Result<Geometry, String> {
        let _op = lock(&self.op);
        autoreleasepool(|_| self.start_locked(config, display_id))
    }

    /// Change what a running capture delivers, without stopping it where that is possible
    /// (the same display). Waits until it has taken effect.
    ///
    /// Resolution, frame rate, cursor visibility, whether sound is captured — or the display
    /// being captured, or following it to a new size — all without tearing the stream down.
    pub fn update(&self, config: CaptureConfig, display_id: Option<u32>) -> Result<Geometry, String> {
        let _op = lock(&self.op);
        autoreleasepool(|_| self.update_locked(config, display_id))
    }

    /// Stop. Waits until it has; no handler is called after. (It waits for a frame or a block
    /// of sound that is being handed over, so not from inside `on_frame` or `on_audio`.)
    pub fn stop(&self) {
        let _op = lock(&self.op);
        autoreleasepool(|_| self.stop_locked());
    }

    /// What is being captured, while it is. (As in the Swift, stopping leaves the last answer
    /// in place: only a start that fails takes it away.)
    pub fn geometry(&self) -> Option<Geometry> {
        *lock(&self.shared.geometry)
    }

    /// How often a display refreshes (Hz). 60 if it won't say.
    pub fn refresh_rate(display_id: u32) -> f64 {
        let reported =
            CGDisplayCopyDisplayMode(display_id).map_or(0.0, |mode| CGDisplayMode::refresh_rate(Some(&mode)));
        if reported > 1.0 { reported } else { 60.0 } // some panels report 0: they run at 60
    }

    fn start_locked(&self, config: CaptureConfig, display_id: Option<u32>) -> Result<Geometry, String> {
        // The Swift is never asked to start while it is running, and would leave the old
        // stream running, out of reach, if it were. One capturer, one stream.
        self.stop_locked();

        let display = find_display(display_id)?;
        let filter = content_filter(&display);
        // SAFETY: a plain property of a filter we own.
        let mut scale = f64::from(unsafe { filter.pointPixelScale() });
        if scale <= 0.0 {
            scale = 1.0;
        }
        {
            let mut state = lock(&self.shared.state);
            state.display = Some(display.clone());
            state.scale = scale;
        }

        let stream_config = make_stream_configuration(&config, &display, scale);
        // SAFETY: the filter and the configuration are valid; the delegate is an object that
        // implements the protocol and that this capturer keeps for as long as it has a stream.
        let stream = unsafe {
            SCStream::initWithFilter_configuration_delegate(
                SCStream::alloc(),
                &filter,
                &stream_config,
                Some(ProtocolObject::from_ref(&*self.output)),
            )
        };
        self.add_output(&stream, SCStreamOutputType::Screen)?;
        if config.audio {
            self.add_output(&stream, SCStreamOutputType::Audio)?;
        }
        // The first frames can arrive before the call below returns: whoever reads the geometry
        // when they do must already find it.
        let geometry = make_geometry(&display, &stream_config);
        *lock(&self.shared.geometry) = Some(geometry);
        {
            let mut state = lock(&self.shared.state);
            state.stream = Some(stream.clone());
            state.audio_output = config.audio;
        }
        self.shared.delivering.store(true, Ordering::Release);
        // SAFETY: the block is one the stream may call once, on any thread, with nil or an error.
        if let Err(error) = wait_done(|done| unsafe { stream.startCaptureWithCompletionHandler(Some(done)) }) {
            self.shared.delivering.store(false, Ordering::Release);
            lock(&self.shared.state).stream = None;
            *lock(&self.shared.geometry) = None;
            return Err(error);
        }
        let mut state = lock(&self.shared.state);
        state.config = Some(config);
        // SAFETY: a plain property of a configuration we own.
        state.applied_interval = unsafe { stream_config.minimumFrameInterval() };
        Ok(geometry)
    }

    fn update_locked(&self, config: CaptureConfig, display_id: Option<u32>) -> Result<Geometry, String> {
        let (stream, current, scale, old, applied_interval, audio_output) = {
            let state = lock(&self.shared.state);
            match (&state.stream, &state.display) {
                (Some(stream), Some(display)) => (
                    stream.clone(),
                    display.clone(),
                    state.scale,
                    state.config,
                    state.applied_interval,
                    state.audio_output,
                ),
                _ => return Err("Capture is not running".to_string()),
            }
        };
        let target = find_display(display_id)?;
        // SAFETY: plain properties of displays the system listed.
        let moved = unsafe {
            target.displayID() != current.displayID()
                || target.width() != current.width()
                || target.height() != current.height()
        };
        let mut filter = None;
        let mut new_scale = scale;
        if moved {
            let f = content_filter(&target);
            // SAFETY: a plain property of a filter we own.
            let s = unsafe { f.pointPixelScale() };
            new_scale = if s > 0.0 { f64::from(s) } else { 1.0 };
            filter = Some(f);
        }
        let stream_config = make_stream_configuration(&config, &target, new_scale);
        // SAFETY: plain properties of a configuration we own.
        let (width, height, interval) =
            unsafe { (stream_config.width(), stream_config.height(), stream_config.minimumFrameInterval()) };
        // Nothing to do if the stream would come out exactly the same (no new encoder, no keyframe).
        if !moved
            && let Some(old) = old
            && let Some(g) = self.geometry()
            && old.fps == config.fps
            && old.show_cursor == config.show_cursor
            && old.pixel_format == config.pixel_format
            && old.audio == config.audio
            && g.stream_width == width
            && g.stream_height == height
            && same_time(interval, applied_interval)
        {
            lock(&self.shared.state).config = Some(config);
            // The display may have changed in ways that leave the stream alone (its refresh rate).
            let fresh = make_geometry(&target, &stream_config);
            *lock(&self.shared.geometry) = Some(fresh);
            return Ok(fresh);
        }
        // Frames in the new shape can arrive before the calls below return: whoever reads the
        // geometry when they do must already find the new one.
        let geometry_before = self.geometry();
        {
            let mut state = lock(&self.shared.state);
            state.display = Some(target.clone());
            state.scale = new_scale;
        }
        let geometry = make_geometry(&target, &stream_config);
        *lock(&self.shared.geometry) = Some(geometry);

        let applied = (|| {
            // Sound that is now wanted needs somewhere to go before it starts to come.
            if config.audio && !audio_output {
                self.add_output(&stream, SCStreamOutputType::Audio)?;
                lock(&self.shared.state).audio_output = true;
            }
            if let Some(filter) = &filter {
                // SAFETY: the block is one the stream may call once, on any thread, with nil or an error.
                wait_done(|done| unsafe { stream.updateContentFilter_completionHandler(filter, Some(done)) })?;
            }
            // SAFETY: as above.
            wait_done(|done| unsafe { stream.updateConfiguration_completionHandler(&stream_config, Some(done)) })?;
            if !config.audio && audio_output {
                // SAFETY: the output is the object that was added for sound.
                unsafe {
                    stream.removeStreamOutput_type_error(
                        ProtocolObject::from_ref(&*self.output),
                        SCStreamOutputType::Audio,
                    )
                }
                .map_err(|error| describe(&error))?;
                lock(&self.shared.state).audio_output = false;
                // A block that was being handed over has been by the time this returns.
                self.audio_queue.exec_sync(|| {});
            }
            Ok(())
        })();
        if let Err(error) = applied {
            {
                let mut state = lock(&self.shared.state);
                state.display = Some(current);
                state.scale = scale;
            }
            *lock(&self.shared.geometry) = geometry_before;
            return Err(error);
        }
        let mut state = lock(&self.shared.state);
        state.config = Some(config);
        state.applied_interval = interval;
        Ok(geometry)
    }

    fn stop_locked(&self) {
        let stream = {
            let mut state = lock(&self.shared.state);
            state.audio_output = false;
            state.stream.take()
        };
        let Some(stream) = stream else { return };
        self.shared.delivering.store(false, Ordering::Release);
        // SAFETY: the block is one the stream may call once, on any thread, with nil or an error.
        let _ = wait_done(|done| unsafe { stream.stopCaptureWithCompletionHandler(Some(done)) });
        // A frame or a block of sound that was being handed over when the capture stopped has
        // been by the time these return, and `delivering` keeps back any that are still to come.
        self.video_queue.exec_sync(|| {});
        self.audio_queue.exec_sync(|| {});
    }

    fn add_output(&self, stream: &SCStream, kind: SCStreamOutputType) -> Result<(), String> {
        let queue = if kind == SCStreamOutputType::Audio { &self.audio_queue } else { &self.video_queue };
        // SAFETY: the output implements the protocol, and the stream retains it and the queue.
        unsafe {
            stream.addStreamOutput_type_sampleHandlerQueue_error(
                ProtocolObject::from_ref(&*self.output),
                kind,
                Some(queue),
            )
        }
        .map_err(|error| describe(&error))
    }
}

impl Drop for ScreenCapturer {
    fn drop(&mut self) {
        // A capture that nobody holds any more would run on for good. This may be any thread,
        // so it does not wait: the block keeps what the stream calls alive until it has stopped.
        let stream = lock(&self.shared.state).stream.take();
        let Some(stream) = stream else { return };
        self.shared.delivering.store(false, Ordering::Release);
        let output = self.output.clone();
        let done = RcBlock::new(move |_error: *mut NSError| {
            let _ = &output;
        });
        // SAFETY: the block is one the stream may call once, on any thread, with nil or an error.
        unsafe { stream.stopCaptureWithCompletionHandler(Some(&done)) };
    }
}

const _: () = {
    const fn send_and_sync<T: Send + Sync>() {}
    send_and_sync::<ScreenCapturer>();
};

// MARK: What the capturer and the stream's callbacks share

struct Shared {
    handlers: CaptureHandlers,
    /// Read from the session's threads while the capture is being changed.
    geometry: Mutex<Option<Geometry>>,
    /// Held only for as long as it takes to read or change a field, never across a wait: the
    /// stream's delegate takes it too.
    state: Mutex<State>,
    /// Whether what the stream hands over is passed on: not once a stop has been asked for.
    delivering: AtomicBool,
    audio_scratch: Mutex<AudioScratch>,
    debug: Mutex<DebugCounts>,
}

struct State {
    stream: Option<Retained<SCStream>>,
    display: Option<Retained<SCDisplay>>,
    scale: f64,
    config: Option<CaptureConfig>,
    applied_interval: CMTime,
    /// Whether the stream has been given somewhere to send sound.
    audio_output: bool,
}

// SAFETY: ScreenCaptureKit's stream and display objects may be used from any thread (the Swift
// uses them from whichever thread its tasks run on). Here they are messaged by one of `start`,
// `update` and `stop` at a time; the delegate only compares the stream's address and lets go of it.
unsafe impl Send for State {}

/// Kept from one block of sound to the next, so that taking one apart allocates nothing.
#[derive(Default)]
struct AudioScratch {
    /// Room for a block's `AudioBufferList` (in `u64`s, for its alignment).
    list: Vec<u64>,
    /// The slices handed to `on_audio`. Empty from one block to the next: what it holds while a
    /// block is being handed over borrows from that block.
    planes: Vec<&'static [f32]>,
}

/// The slices of one block of sound, gone from the vector when this is.
struct Emptied<'a, 'b>(&'a mut Vec<&'b [f32]>);

impl Drop for Emptied<'_, '_> {
    fn drop(&mut self) {
        self.0.clear();
    }
}

struct DebugCounts {
    counts: BTreeMap<isize, usize>,
    gaps: BTreeMap<i64, usize>,
    last_pts: f64,
    since: f64,
}

impl Shared {
    fn sample(&self, sample: &CMSampleBuffer, kind: SCStreamOutputType) {
        // SAFETY: the stream hands over a valid sample buffer for the duration of the call.
        if !unsafe { sample.is_valid() } || !self.delivering.load(Ordering::Acquire) {
            return;
        }
        if kind == SCStreamOutputType::Screen {
            self.frame(sample);
        } else if kind == SCStreamOutputType::Audio {
            self.audio(sample);
        }
    }

    fn frame(&self, sample: &CMSampleBuffer) {
        let status = frame_status(sample);
        // SAFETY: a valid sample buffer; what it holds is retained before it is handed on.
        let pixel_buffer =
            if status == Some(SCFrameStatus::Complete.0) { unsafe { sample.image_buffer() } } else { None };
        let Some(pixel_buffer) = pixel_buffer else {
            if remotemac_core::log::mirrors_to_stderr() {
                self.debug_count(status, None);
            }
            return;
        };
        // SAFETY: a valid sample buffer; the time is plain data.
        let (pts, seconds) = unsafe {
            let pts = sample.presentation_time_stamp();
            (pts, pts.seconds())
        };
        if remotemac_core::log::mirrors_to_stderr() {
            self.debug_count(status, Some(seconds));
        }
        // The system stamps a frame with when it was on the display, in seconds of the host's
        // clock: the one `Clock` reads.
        let flags = pts.flags;
        let micros =
            if flags.contains(CMTimeFlags::Valid) { (seconds.max(0.0) * 1e6) as u64 } else { Clock::now_micros() };
        (self.handlers.on_frame)(PixelBuffer::new(pixel_buffer), micros);
    }

    /// Take the float samples out of a block of sound and hand them to `on_audio`: one slice per
    /// channel when it is planar (which is usual), one slice when it is interleaved stereo.
    fn audio(&self, sample: &CMSampleBuffer) {
        // SAFETY: a valid sample buffer; the description it returns is retained, and the pointer
        // into it is nil or valid for as long as the description is.
        let Some(format) = (unsafe { sample.format_description() }) else { return };
        let Some(format) = (unsafe { CMAudioFormatDescriptionGetStreamBasicDescription(&format).as_ref() }) else {
            return;
        };
        // SAFETY: a valid sample buffer.
        let Ok(frames) = usize::try_from(unsafe { sample.num_samples() }) else { return };
        if frames == 0 {
            return;
        }

        let mut scratch = lock(&self.audio_scratch);
        let scratch = &mut *scratch;
        let mut needed = 0usize;
        // SAFETY: with no list to fill in, this only says how large one has to be.
        let status = unsafe {
            sample.audio_buffer_list_with_retained_block_buffer(
                &mut needed,
                ptr::null_mut(),
                0,
                None,
                None,
                0,
                ptr::null_mut(),
            )
        };
        if status != 0 || needed < size_of::<AudioBufferList>() {
            return;
        }
        let words = needed.div_ceil(size_of::<u64>());
        if scratch.list.len() < words {
            scratch.list.resize(words, 0);
        }
        let list = scratch.list.as_mut_ptr().cast::<AudioBufferList>();
        let mut block: *mut CMBlockBuffer = ptr::null_mut();
        // SAFETY: `list` points to at least `needed` writable bytes, aligned for the list. The
        // flag has the samples moved if they are not where a float may be read from. (The size
        // given is the size asked for, not the room there is: the system refuses any other.)
        let status = unsafe {
            sample.audio_buffer_list_with_retained_block_buffer(
                ptr::null_mut(),
                list,
                needed,
                None,
                None,
                kCMSampleBufferFlag_AudioBufferList_Assure16ByteAlignment,
                &mut block,
            )
        };
        if status != 0 {
            return;
        }
        // SAFETY: on success the block buffer comes retained, for the caller to release. It owns
        // the memory the list points into, so it is kept until `on_audio` has returned.
        let Some(_block) = NonNull::new(block).map(|block| unsafe { CFRetained::from_raw(block) }) else { return };
        // SAFETY: the call filled in the count, and that many buffers after it, within `needed` bytes.
        let buffers: &[AudioBuffer] = unsafe {
            let count = (*list).mNumberBuffers as usize;
            if std::mem::offset_of!(AudioBufferList, mBuffers) + count * size_of::<AudioBuffer>() > needed {
                return;
            }
            std::slice::from_raw_parts((&raw const (*list).mBuffers).cast::<AudioBuffer>(), count)
        };

        if format.mFormatFlags & kAudioFormatFlagIsNonInterleaved != 0 {
            // SAFETY: only the lifetime differs. The vector is emptied here, and again (whatever
            // happens) before the block's memory can go away, so that nothing borrowed from this
            // block is ever there to be taken for `'static`.
            let planes = Emptied(unsafe { &mut *(&raw mut scratch.planes).cast::<Vec<&[f32]>>() });
            planes.0.clear();
            for buffer in buffers {
                if buffer.mData.is_null() {
                    continue;
                }
                // A channel that holds less than the block says it does: none of it is passed on.
                let Some(plane) = samples(buffer, frames) else { return };
                planes.0.push(plane);
            }
            if !planes.0.is_empty() {
                (self.handlers.on_audio)(SystemAudio::Planar(planes.0));
            }
        } else if format.mChannelsPerFrame == 2
            && let Some(first) = buffers.first()
            && let Some(interleaved) = samples(first, frames * 2)
        {
            (self.handlers.on_audio)(SystemAudio::Interleaved(interleaved));
        }
    }

    fn stopped(&self, stream: &SCStream, error: &NSError) {
        let ours = {
            let mut state = lock(&self.state);
            // Otherwise it is one we stopped ourselves, to start another.
            if state.stream.as_deref().is_some_and(|ours| ptr::eq(ours, stream)) { state.stream.take() } else { None }
        };
        if ours.is_none() {
            return;
        }
        let why = describe(error);
        remotemac_core::error!("screen capture stopped: {why}");
        (self.handlers.on_stopped)(why);
    }

    /// Diagnostics (`REMOTEMAC_LOG=1`): per second, how many frames of each status the system
    /// delivered and the spacing between changed frames (ms → count).
    fn debug_count(&self, status: Option<isize>, pts: Option<f64>) {
        let mut debug = lock(&self.debug);
        *debug.counts.entry(status.unwrap_or(-1)).or_insert(0) += 1;
        if let Some(pts) = pts {
            if debug.last_pts > 0.0 {
                let gap = ((pts - debug.last_pts) * 1000.0).round() as i64;
                *debug.gaps.entry(gap).or_insert(0) += 1;
            }
            debug.last_pts = pts;
        }
        let now = Clock::now();
        if now - debug.since < 1.0 {
            return;
        }
        let counts: Vec<String> =
            debug.counts.iter().map(|(status, count)| format!("status{status}={count}")).collect();
        let gaps: Vec<String> = debug.gaps.iter().map(|(ms, count)| format!("{ms}ms×{count}")).collect();
        remotemac_core::debug!("capture/s: {}  gaps {}", counts.join(" "), gaps.join(" "));
        debug.counts.clear();
        debug.gaps.clear();
        debug.since = now;
    }
}

// MARK: The object ScreenCaptureKit calls

define_class!(
    // SAFETY: NSObject has no requirements of a subclass, and this one does not implement `Drop`.
    #[unsafe(super(NSObject))]
    #[ivars = Arc<Shared>]
    struct StreamOutput;

    // SAFETY: an NSObject is all this protocol asks for.
    unsafe impl NSObjectProtocol for StreamOutput {}

    // SAFETY: the protocol's one method (optional), with the arguments the stream calls it with:
    // the stream, a sample buffer, and which kind of output it is.
    unsafe impl SCStreamOutput for StreamOutput {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn did_output_sample_buffer(&self, _stream: &SCStream, sample: &CMSampleBuffer, kind: SCStreamOutputType) {
            contained("a captured sample", || self.ivars().sample(sample, kind));
        }
    }

    // SAFETY: one of the protocol's methods (all optional), with the arguments the stream calls
    // it with: the stream and an error.
    unsafe impl SCStreamDelegate for StreamOutput {
        #[unsafe(method(stream:didStopWithError:))]
        fn stream_did_stop_with_error(&self, stream: &SCStream, error: &NSError) {
            contained("the end of the capture", || self.ivars().stopped(stream, error));
        }
    }
);

impl StreamOutput {
    fn new(shared: Arc<Shared>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(shared);
        // SAFETY: NSObject's `init`, on an object whose instance variables are set.
        unsafe { msg_send![super(this), init] }
    }
}

/// Run what a system callback asks for. A panic must not unwind into the framework that called.
fn contained(what: &str, work: impl FnOnce()) {
    if catch_unwind(AssertUnwindSafe(work)).is_err() {
        remotemac_core::error!("screen capture: a panic while handling {what}");
    }
}

// MARK: Pieces

/// `kCMTimeInvalid`: what no interval asked for is ever equal to.
const INVALID_TIME: CMTime = CMTime { value: 0, timescale: 0, flags: CMTimeFlags(0), epoch: 0 };

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn describe(error: &NSError) -> String {
    error.localizedDescription().to_string()
}

fn same_time(a: CMTime, b: CMTime) -> bool {
    // SAFETY: compares two plain values.
    unsafe { a.compare(b) == 0 }
}

/// Ask the system for something it answers through a completion handler that takes only an
/// error, and wait for the answer.
fn wait_done(ask: impl FnOnce(&DynBlock<dyn Fn(*mut NSError)>)) -> Result<(), String> {
    let (tx, rx) = mpsc::sync_channel::<Result<(), String>>(1);
    let done = RcBlock::new(move |error: *mut NSError| {
        // SAFETY: nil, or an error that is valid for the duration of the call.
        let result = match unsafe { error.as_ref() } {
            Some(error) => Err(describe(error)),
            None => Ok(()),
        };
        let _ = tx.try_send(result);
    });
    ask(&done);
    // The system has its own reference to the block now: were it to let go of it without
    // calling it, the wait below would end rather than last for ever.
    drop(done);
    rx.recv().unwrap_or_else(|_| Err("The system did not answer".to_string()))
}

fn shareable_content() -> Result<Retained<SCShareableContent>, String> {
    let (tx, rx) = mpsc::sync_channel::<Result<Retained<SCShareableContent>, String>>(1);
    let done = RcBlock::new(move |content: *mut SCShareableContent, error: *mut NSError| {
        // SAFETY: nil, or content that is valid for the duration of the call: it is retained to
        // outlast it.
        let content = unsafe { Retained::retain(content) };
        // SAFETY: nil, or an error that is valid for the duration of the call.
        let error = unsafe { error.as_ref() };
        let result = match content {
            Some(content) => Ok(content),
            None => Err(error.map_or_else(|| "No shareable content".to_string(), describe)),
        };
        let _ = tx.try_send(result);
    });
    // SAFETY: the block is one the system may call once, on any thread.
    unsafe {
        SCShareableContent::getShareableContentExcludingDesktopWindows_onScreenWindowsOnly_completionHandler(
            false, false, &done,
        );
    }
    drop(done);
    rx.recv().unwrap_or_else(|_| Err("The system did not answer".to_string()))
}

/// `display_id` `None` means the main display.
fn find_display(display_id: Option<u32>) -> Result<Retained<SCDisplay>, String> {
    let wanted = display_id.unwrap_or_else(|| CGMainDisplayID());
    // A display that has only just appeared or changed size can take a moment to be listed as it now is.
    for attempt in 0..10 {
        let content = shareable_content()?;
        // SAFETY: a plain property of what the system listed.
        let displays = unsafe { content.displays() };
        // SAFETY: a plain property of a display the system listed.
        let listed = displays.iter().find(|display| unsafe { display.displayID() } == wanted);
        if let Some(display) = listed {
            let bounds = CGDisplayBounds(wanted);
            // SAFETY: plain properties of a display the system listed.
            let (width, height) = unsafe { (display.width(), display.height()) };
            if attempt == 9 || (width == bounds.size.width as isize && height == bounds.size.height as isize) {
                return Ok(display);
            }
        } else if display_id.is_none() || attempt == 9 {
            if let Some(any) = displays.firstObject() {
                return Ok(any);
            }
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Err("No display available to capture".to_string())
}

fn content_filter(display: &SCDisplay) -> Retained<SCContentFilter> {
    // SAFETY: a display the system listed, and no windows to leave out.
    unsafe { SCContentFilter::initWithDisplay_excludingWindows(SCContentFilter::alloc(), display, &NSArray::new()) }
}

fn make_geometry(display: &SCDisplay, stream_config: &SCStreamConfiguration) -> Geometry {
    // SAFETY: plain properties of a display the system listed and of a configuration we own.
    let (display_id, stream_width, stream_height) =
        unsafe { (display.displayID(), stream_config.width(), stream_config.height()) };
    let bounds = CGDisplayBounds(display_id);
    Geometry {
        display_id,
        bounds: Rect::new(bounds.origin.x, bounds.origin.y, bounds.size.width, bounds.size.height),
        stream_width,
        stream_height,
        refresh_rate: ScreenCapturer::refresh_rate(display_id),
    }
}

/// The least time the system is to leave between two frames, which is how a frame rate is asked for.
///
/// When every refresh of the display is wanted, the limit is half a refresh, so that nothing the
/// display does can count as "too soon": a limit of just under one refresh leaves it to the system
/// to drop a frame whenever two refreshes come a little close together, which a display made in
/// software has every reason to do.
///
/// When fewer are wanted, it is slightly less than the period asked for. The system's rule is not a
/// plain "no sooner than": an exact 1/60 s on a 120 Hz display gives an uneven 16.7 / 25 ms cadence
/// (visible judder), and a limit well under the period lets extra frames through (13.3 ms gives 71
/// frames a second, not 60); with about 8% of slack every second refresh passes, evenly.
fn minimum_frame_interval(fps: usize, refresh_rate: f64) -> CMTime {
    let fps = fps.max(1);
    if fps as f64 >= refresh_rate * 0.95 && refresh_rate > 1.0 {
        return CMTime {
            value: (500_000.0 / refresh_rate).round() as i64,
            timescale: 1_000_000,
            flags: CMTimeFlags::Valid,
            epoch: 0,
        };
    }
    let timescale = i32::try_from(fps.saturating_mul(108)).unwrap_or(i32::MAX);
    CMTime { value: 100, timescale, flags: CMTimeFlags::Valid, epoch: 0 }
}

/// The size of the stream for a display of `width` × `height` points at `scale` pixels a point:
/// fitted inside what the viewer asked for, never enlarged, and even both ways.
fn stream_size(width: isize, height: isize, scale: f64, max_width: usize, max_height: usize) -> (usize, usize) {
    let pixel_width = width as f64 * scale;
    let pixel_height = height as f64 * scale;
    // Fit inside the viewer's request; never upscale.
    let fit = 1f64.min(max_width.max(320) as f64 / pixel_width).min(max_height.max(200) as f64 / pixel_height);
    let even = |pixels: f64| (((pixels * fit / 2.0).round() as usize) * 2).max(2);
    (even(pixel_width), even(pixel_height))
}

fn make_stream_configuration(
    config: &CaptureConfig,
    display: &SCDisplay,
    scale: f64,
) -> Retained<SCStreamConfiguration> {
    // SAFETY: plain properties of a display the system listed.
    let (display_id, display_width, display_height) =
        unsafe { (display.displayID(), display.width(), display.height()) };
    let (width, height) = stream_size(display_width, display_height, scale, config.max_width, config.max_height);
    // SAFETY: setting plain properties of a configuration made here; the two names are constants
    // of the system's.
    unsafe {
        let c = SCStreamConfiguration::new();
        c.setWidth(width);
        c.setHeight(height);
        c.setMinimumFrameInterval(minimum_frame_interval(config.fps, ScreenCapturer::refresh_rate(display_id)));
        c.setPixelFormat(config.pixel_format);
        c.setColorSpaceName(kCGColorSpaceSRGB);
        c.setColorMatrix(kCGDisplayStreamYCbCrMatrix_ITU_R_709_2);
        c.setShowsCursor(config.show_cursor);
        // Surfaces of headroom: we hold one to re-encode while the screen is still, and the encoder works on
        // up to two at once (it is pipelined). Running out would stall the capture.
        c.setQueueDepth(6);
        c.setCapturesAudio(config.audio);
        c.setSampleRate(AudioWire::SAMPLE_RATE as isize);
        c.setChannelCount(2);
        c.setExcludesCurrentProcessAudio(true);
        c
    }
}

/// What the system says a frame is: its `SCFrameStatus`, from the first of the sample's attachments.
fn frame_status(sample: &CMSampleBuffer) -> Option<isize> {
    // SAFETY: a valid sample buffer; the array is retained for as long as it is looked at here.
    let attachments = unsafe { sample.sample_attachments_array(false) }?;
    if attachments.count() < 1 {
        return None;
    }
    // SAFETY: index 0 is within the array, whose elements are CoreFoundation objects that it
    // keeps alive; what kind each is gets checked before it is used as that.
    let first = unsafe { attachments.value_at_index(0).cast::<CFType>().as_ref() }?;
    let info = first.downcast_ref::<CFDictionary>()?;
    // SAFETY: a constant of the system's, there for as long as the framework is loaded.
    let key: &NSString = unsafe { SCStreamFrameInfoStatus };
    // SAFETY: the key is a string (an `NSString` is a `CFString`), which is what the dictionary's
    // keys are; its values are CoreFoundation objects that it keeps alive.
    let value = unsafe { info.value(ptr::from_ref(key).cast()).cast::<CFType>().as_ref() }?;
    value.downcast_ref::<CFNumber>()?.as_isize()
}

/// `count` float samples at the start of an audio buffer, if it holds that many where a float
/// can be read from.
fn samples(buffer: &AudioBuffer, count: usize) -> Option<&[f32]> {
    let data = buffer.mData.cast::<f32>().cast_const();
    if data.is_null() || !data.is_aligned() || (buffer.mDataByteSize as usize) < count.checked_mul(size_of::<f32>())? {
        return None;
    }
    // SAFETY: the buffer says it holds at least `count` floats' worth of bytes at `data`, which
    // is aligned for them; they stay put for as long as the block buffer that owns them, which
    // outlives every use of the slice.
    Some(unsafe { std::slice::from_raw_parts(data, count) })
}

#[cfg(test)]
mod tests {
    use std::ffi::c_void;

    use objc2_core_audio_types::{
        AudioStreamBasicDescription, kAudioFormatFlagIsFloat, kAudioFormatFlagIsPacked, kAudioFormatLinearPCM,
    };
    use objc2_core_media::{
        CMAudioFormatDescription, CMAudioFormatDescriptionCreate, CMAudioSampleBufferCreateReadyWithPacketDescriptions,
        kCMBlockBufferAssureMemoryNowFlag,
    };

    use super::*;

    /// A block of float sound made by hand, laid out as the system lays one out: interleaved,
    /// or one channel after another.
    fn sound_block(samples: &[f32], channels: u32, planar: bool) -> CFRetained<CMSampleBuffer> {
        let frames = samples.len() / channels as usize;
        let per_frame = 4 * if planar { 1 } else { channels };
        let mut description = AudioStreamBasicDescription {
            mSampleRate: 48_000.0,
            mFormatID: kAudioFormatLinearPCM,
            mFormatFlags: kAudioFormatFlagIsFloat
                | kAudioFormatFlagIsPacked
                | if planar { kAudioFormatFlagIsNonInterleaved } else { 0 },
            mBytesPerPacket: per_frame,
            mFramesPerPacket: 1,
            mBytesPerFrame: per_frame,
            mChannelsPerFrame: channels,
            mBitsPerChannel: 32,
            mReserved: 0,
        };
        let bytes = size_of_val(samples);
        // SAFETY: every pointer is to a local that lives through the call it is given to, each
        // object made is checked for before it is used, and comes retained for us to release.
        unsafe {
            let mut format: *const CMAudioFormatDescription = ptr::null();
            let status = CMAudioFormatDescriptionCreate(
                None,
                NonNull::from(&mut description),
                0,
                ptr::null(),
                0,
                ptr::null(),
                None,
                NonNull::from(&mut format),
            );
            assert_eq!(status, 0);
            let format = CFRetained::from_raw(NonNull::new(format.cast_mut()).expect("a format description"));

            let mut block: *mut CMBlockBuffer = ptr::null_mut();
            let status = CMBlockBuffer::create_with_memory_block(
                None,
                ptr::null_mut(),
                bytes,
                None,
                ptr::null(),
                0,
                bytes,
                kCMBlockBufferAssureMemoryNowFlag,
                NonNull::from(&mut block),
            );
            assert_eq!(status, 0);
            let block = CFRetained::from_raw(NonNull::new(block).expect("a block buffer"));
            let source = NonNull::from(samples).cast::<c_void>();
            assert_eq!(CMBlockBuffer::replace_data_bytes(source, &block, 0, bytes), 0);

            let mut sample: *mut CMSampleBuffer = ptr::null_mut();
            let status = CMAudioSampleBufferCreateReadyWithPacketDescriptions(
                None,
                &block,
                &format,
                frames as isize,
                CMTime { value: 0, timescale: 48_000, flags: CMTimeFlags::Valid, epoch: 0 },
                ptr::null(),
                NonNull::from(&mut sample),
            );
            assert_eq!(status, 0);
            CFRetained::from_raw(NonNull::new(sample).expect("a sample buffer"))
        }
    }

    #[derive(Debug, PartialEq)]
    enum Heard {
        Planar(Vec<Vec<f32>>),
        Interleaved(Vec<f32>),
    }

    #[test]
    fn sound_is_handed_over_by_channel_or_interleaved() {
        let heard = Arc::new(Mutex::new(Vec::new()));
        let capturer = ScreenCapturer::new(CaptureHandlers {
            on_frame: Box::new(|_, _| {}),
            on_audio: Box::new({
                let heard = heard.clone();
                move |audio| {
                    lock(&heard).push(match audio {
                        SystemAudio::Planar(planes) => Heard::Planar(planes.iter().map(|p| p.to_vec()).collect()),
                        SystemAudio::Interleaved(samples) => Heard::Interleaved(samples.to_vec()),
                    })
                }
            }),
            on_stopped: Box::new(|_| {}),
        });
        let shared = &capturer.shared;

        // Planar stereo, as the system usually sends it: one slice a channel.
        shared.audio(&sound_block(&[0.1, 0.2, 0.3, -0.1, -0.2, -0.3], 2, true));
        // Interleaved stereo: one slice.
        shared.audio(&sound_block(&[0.1, -0.1, 0.2, -0.2], 2, false));
        // Interleaved, but not stereo: not passed on.
        shared.audio(&sound_block(&[0.5, 0.5, 0.5], 1, false));
        shared.audio(&sound_block(&[0.5; 12], 3, false));
        // More channels than the list last held room for, then fewer again.
        let six: Vec<f32> = (0..12).map(|i| i as f32 / 16.0).collect();
        shared.audio(&sound_block(&six, 6, true));
        shared.audio(&sound_block(&[0.75, 0.25], 1, true));

        assert_eq!(
            *lock(&heard),
            vec![
                Heard::Planar(vec![vec![0.1, 0.2, 0.3], vec![-0.1, -0.2, -0.3]]),
                Heard::Interleaved(vec![0.1, -0.1, 0.2, -0.2]),
                Heard::Planar(six.chunks(2).map(|c| c.to_vec()).collect()),
                Heard::Planar(vec![vec![0.75, 0.25]]),
            ]
        );
        // Nothing of a block is kept once it has been handed over.
        assert!(lock(&shared.audio_scratch).planes.is_empty());
    }

    #[test]
    fn samples_are_only_what_a_buffer_holds() {
        let data = [0.25f32, -0.5, 1.0, 0.0];
        let buffer = |bytes: u32, data: *const u8| AudioBuffer {
            mNumberChannels: 1,
            mDataByteSize: bytes,
            mData: data as *mut c_void,
        };
        let start = data.as_ptr().cast::<u8>();
        assert_eq!(samples(&buffer(16, start), 4), Some(&data[..]));
        assert_eq!(samples(&buffer(16, start), 2), Some(&data[..2]));
        assert_eq!(samples(&buffer(16, start), 5), None);
        assert_eq!(samples(&buffer(15, start), 4), None);
        assert_eq!(samples(&buffer(16, ptr::null()), 4), None);
        // Not where a float can be read from.
        assert_eq!(samples(&buffer(8, start.wrapping_add(1)), 2), None);
        assert_eq!(samples(&buffer(16, start), usize::MAX), None);
    }

    fn interval(fps: usize, refresh_rate: f64) -> (i64, i32) {
        let t = minimum_frame_interval(fps, refresh_rate);
        let (value, timescale, flags) = (t.value, t.timescale, t.flags);
        assert_eq!(flags, CMTimeFlags::Valid);
        (value, timescale)
    }

    #[test]
    fn every_refresh_asks_for_half_a_refresh() {
        assert_eq!(interval(60, 60.0), (8333, 1_000_000));
        assert_eq!(interval(120, 120.0), (4167, 1_000_000));
        assert_eq!(interval(120, 60.0), (8333, 1_000_000));
        // Within 5% of the display's rate counts as all of it.
        assert_eq!(interval(57, 60.0), (8333, 1_000_000));
        assert_eq!(interval(56, 60.0), (100, 56 * 108));
    }

    #[test]
    fn fewer_frames_ask_for_a_little_under_the_period() {
        assert_eq!(interval(60, 120.0), (100, 6480));
        assert_eq!(interval(30, 60.0), (100, 3240));
        assert_eq!(interval(15, 120.0), (100, 1620));
        assert_eq!(interval(0, 60.0), (100, 108));
        // A display that will not say how fast it is: never "every refresh".
        assert_eq!(interval(60, 1.0), (100, 6480));
    }

    #[test]
    fn interval_asked_for_is_never_the_invalid_one() {
        assert!(!same_time(minimum_frame_interval(60, 60.0), INVALID_TIME));
        assert!(same_time(minimum_frame_interval(60, 120.0), minimum_frame_interval(60, 120.0)));
        assert!(!same_time(minimum_frame_interval(60, 120.0), minimum_frame_interval(30, 120.0)));
    }

    #[test]
    fn stream_fits_the_request_and_is_even() {
        // A 1728 × 1117 point display at 2×, into 1920 × 1080: the height decides.
        assert_eq!(stream_size(1728, 1117, 2.0, 1920, 1080), (1670, 1080));
        // Never enlarged.
        assert_eq!(stream_size(1280, 720, 1.0, 4000, 3000), (1280, 720));
        // A request smaller than 320 × 200 counts as that.
        assert_eq!(stream_size(1280, 720, 1.0, 100, 100), (320, 180));
        // Odd sizes round to the nearest even one (a half away from zero).
        assert_eq!(stream_size(1365, 767, 1.0, 4000, 3000), (1366, 768));
        assert_eq!(stream_size(1363, 765, 1.0, 4000, 3000), (1364, 766));
        // Nothing to show still makes a stream.
        assert_eq!(stream_size(0, 0, 2.0, 1920, 1080), (2, 2));
    }
}
