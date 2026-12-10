//! What the viewer plays and records: the remote Mac's sound out of this one's speakers, and
//! this Mac's microphone and camera for the remote Mac's apps.
//! (Port of `App/Sources/Viewer/ViewerMedia.swift`.)

use std::cell::{Cell, UnsafeCell};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use block2::RcBlock;
use dispatch2::{DispatchQoS, DispatchQueue, DispatchQueueAttr, DispatchRetained, DispatchTime, GlobalQueueIdentifier};
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{AnyObject, Bool, NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{AnyThread, DefinedClass, define_class, msg_send};
use objc2_av_foundation::{
    AVAuthorizationStatus, AVCaptureConnection, AVCaptureDevice, AVCaptureDeviceDiscoverySession, AVCaptureDeviceInput, AVCaptureDevicePosition,
    AVCaptureDeviceTypeBuiltInWideAngleCamera, AVCaptureDeviceTypeContinuityCamera, AVCaptureDeviceTypeExternal, AVCaptureOutput, AVCaptureSession,
    AVCaptureSessionPreset1280x720, AVCaptureSessionPreset1920x1080, AVCaptureVideoDataOutput, AVCaptureVideoDataOutputSampleBufferDelegate,
    AVMediaType, AVMediaTypeAudio, AVMediaTypeVideo,
};
use objc2_avf_audio::{
    AVAudioBuffer, AVAudioConverter, AVAudioConverterInputStatus, AVAudioEngine, AVAudioEngineConfigurationChangeNotification, AVAudioFormat,
    AVAudioFrameCount, AVAudioPCMBuffer, AVAudioPacketCount, AVAudioSinkNode, AVAudioSourceNode,
    AVAudioVoiceProcessingOtherAudioDuckingConfiguration, AVAudioVoiceProcessingOtherAudioDuckingLevel,
};
use objc2_core_audio_types::{AudioBuffer, AudioBufferList, AudioTimeStamp};
use objc2_core_foundation::CFString;
use objc2_core_media::CMSampleBuffer;
use objc2_core_video::{kCVPixelBufferPixelFormatTypeKey, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange};
use objc2_foundation::{NSArray, NSDictionary, NSNotification, NSNotificationCenter, NSNumber, NSString};
use remotemac_core::{AudioJitterBuffer, AudioWire, Clock, PcmPacketizer, SampleFifo};

use crate::PixelBuffer;
use crate::camera::VirtualCameraConstants;
use crate::util::{Worker, on_main};

/// `OSStatus`: what the engine's blocks answer with.
type Status = i32;
const NO_ERR: Status = 0;

/// The most stereo frames the render block fills in one call.
const MAX_RENDER_FRAMES: usize = 8192;
/// A second of microphone at the wire's rate.
const MIC_FIFO_SAMPLES: usize = 48_000;
/// How often what the microphone has recorded is cut into packets: a packet's worth of time.
const MIC_DRAIN_INTERVAL: Duration = Duration::from_millis(5);
/// How long after the engine says its configuration changed it is rebuilt.
const CONFIGURATION_CHANGE_DELAY_NANOS: i64 = 300_000_000;

type PacketHandler = dyn Fn(&[u8], u32) + Send + Sync;
type FrameHandler = Arc<dyn Fn(PixelBuffer, u64) + Send + Sync>;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Run `work`. A panic in it is reported and goes no further: under most of what is run here
/// are the system's frames, which a panic must never reach.
fn contained<R>(what: &str, work: impl FnOnce() -> R) -> Option<R> {
    match catch_unwind(AssertUnwindSafe(work)) {
        Ok(result) => Some(result),
        Err(_) => {
            remotemac_core::error!("{what} panicked");
            None
        }
    }
}

/// Give the calling thread the priority of the Swift's `.userInteractive` queues.
fn user_interactive() {
    // SAFETY: changes how the calling thread is scheduled and nothing else.
    unsafe { libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE, 0) };
}

/// Whether the user has already allowed this kind of capture. Only reads what was decided:
/// nothing here ever asks.
fn authorized(media_type: Option<&'static AVMediaType>) -> bool {
    let Some(media_type) = media_type else { return false };
    // SAFETY: a class method given one of AVFoundation's own media type constants.
    unsafe { AVCaptureDevice::authorizationStatusForMediaType(media_type) == AVAuthorizationStatus::Authorized }
}

/// Deinterleaved 32-bit float, what the engine works in.
fn standard_format(sample_rate: f64, channels: u32) -> Option<Retained<AVAudioFormat>> {
    // SAFETY: an initialiser that takes two numbers and answers nil for ones it cannot use.
    unsafe { AVAudioFormat::initStandardFormatWithSampleRate_channels(AVAudioFormat::alloc(), sample_rate, channels) }
}

// MARK: The audio I/O thread

/// What the engine's two blocks work with on the audio I/O thread. Nothing reached through it
/// from there locks, allocates, logs or sends an Objective-C message.
struct RealTime {
    /// Play nothing, without stopping.
    muted: AtomicBool,
    /// Host → viewer system audio (stereo).
    playback: Arc<AudioJitterBuffer>,
    /// Interleaved stereo out of `playback`, on its way to the device's two buffers. Only the
    /// render block uses it, and only while it holds `rendering`.
    scratch: UnsafeCell<Box<[f32]>>,
    rendering: AtomicBool,
    /// The microphone's first channel, written here and drained by the packetising timer.
    mic_fifo: Arc<SampleFifo>,
    /// How many times the render block has been called.
    renders: AtomicU64,
}

// SAFETY: `scratch` is the only field that is not `Sync` by itself, and it is only reached by
// whoever has taken `rendering`: one thread at a time.
unsafe impl Sync for RealTime {}

impl RealTime {
    fn new() -> Self {
        Self {
            muted: AtomicBool::new(false),
            playback: Arc::new(AudioJitterBuffer::new(2, 35.0)),
            scratch: UnsafeCell::new(vec![0.0; MAX_RENDER_FRAMES * 2].into_boxed_slice()),
            rendering: AtomicBool::new(false),
            mic_fifo: Arc::new(SampleFifo::new(MIC_FIFO_SAMPLES)),
            renders: AtomicU64::new(0),
        }
    }

    /// The source node's render block: the host's sound into the buffers the engine wants
    /// filled, one per channel, or mixed down into the one there is.
    ///
    /// # Safety
    /// `is_silence` and `list` are the engine's, valid for this call: the list has
    /// `mNumberBuffers` buffers, each null or `mDataByteSize` bytes of `f32` samples that
    /// nothing else is using.
    unsafe fn render(&self, is_silence: NonNull<Bool>, frame_count: AVAudioFrameCount, list: NonNull<AudioBufferList>) -> Status {
        self.renders.fetch_add(1, Ordering::Relaxed);
        let frames = (frame_count as usize).min(MAX_RENDER_FRAMES);
        // SAFETY: `mBuffers` is declared with one element and has `mNumberBuffers` of them
        // (the caller's promise); nothing writes to the list itself during the call.
        let buffers: &[AudioBuffer] = unsafe {
            let list = list.as_ptr();
            std::slice::from_raw_parts((&raw const (*list).mBuffers).cast::<AudioBuffer>(), (*list).mNumberBuffers as usize)
        };
        // (Somebody else in here never happens, with one engine running at a time. If it
        // did, the scratch buffer would be theirs: silence, as when muted.)
        if self.muted.load(Ordering::Relaxed) || self.rendering.swap(true, Ordering::Acquire) {
            for buffer in buffers {
                if !buffer.mData.is_null() {
                    // SAFETY: the buffer is `mDataByteSize` bytes, ours to fill.
                    unsafe { ptr::write_bytes(buffer.mData.cast::<u8>(), 0, buffer.mDataByteSize as usize) };
                }
            }
            // SAFETY: the engine's flag, valid for this call.
            unsafe { is_silence.write(Bool::YES) };
            return NO_ERR;
        }
        // SAFETY: `rendering` was false and is now true: nobody else has the scratch buffer.
        let scratch = unsafe { &mut *self.scratch.get() };
        let scratch = &mut scratch[..frames * 2];
        self.playback.pull(scratch);

        // Where a buffer's samples go and how many of the frames it has room for (all of
        // them: the engine's buffers are as long as the frame count it asks for).
        let samples = |buffer: &AudioBuffer| {
            (!buffer.mData.is_null()).then(|| (buffer.mData.cast::<f32>(), frames.min(buffer.mDataByteSize as usize / size_of::<f32>())))
        };
        let first = buffers.first().and_then(samples);
        if let (Some((left, left_room)), Some((right, right_room))) = (first, buffers.get(1).and_then(samples)) {
            for (i, frame) in scratch.chunks_exact(2).enumerate() {
                // SAFETY: `i` is within each buffer's room, and `f32` samples are what
                // these buffers were allocated for.
                unsafe {
                    if i < left_room {
                        left.add(i).write(frame[0]);
                    }
                    if i < right_room {
                        right.add(i).write(frame[1]);
                    }
                }
            }
        } else if let Some((mono, room)) = first {
            for (i, frame) in scratch.chunks_exact(2).take(room).enumerate() {
                // SAFETY: as above.
                unsafe { mono.add(i).write((frame[0] + frame[1]) * 0.5) };
            }
        }
        self.rendering.store(false, Ordering::Release);
        NO_ERR
    }

    /// The sink node's block. Real-time thread: just copy the first channel out.
    ///
    /// # Safety
    /// `list` is the engine's, valid for this call: its first buffer, if it has one, is null
    /// or `mDataByteSize` bytes of `f32` samples.
    unsafe fn capture(&self, frame_count: AVAudioFrameCount, list: NonNull<AudioBufferList>) -> Status {
        // SAFETY: the caller's promise; the first buffer is only read when there is one.
        let first = unsafe {
            let list = list.as_ptr();
            if (*list).mNumberBuffers == 0 {
                return NO_ERR;
            }
            (*list).mBuffers[0]
        };
        if first.mData.is_null() {
            return NO_ERR;
        }
        let count = (frame_count as usize).min(first.mDataByteSize as usize / size_of::<f32>());
        // SAFETY: `count` samples are within the buffer's `mDataByteSize` bytes, which hold
        // `f32` samples for the length of this call.
        let samples = unsafe { std::slice::from_raw_parts(first.mData.cast::<f32>().cast_const(), count) };
        self.mic_fifo.push(samples);
        NO_ERR
    }
}

/// The node the engine asks for the host's sound. Its block runs on the audio I/O thread.
fn source_node(realtime: Arc<RealTime>, format: &AVAudioFormat) -> Retained<AVAudioSourceNode> {
    let render = RcBlock::new(
        move |is_silence: NonNull<Bool>,
              _timestamp: NonNull<AudioTimeStamp>,
              frame_count: AVAudioFrameCount,
              output: NonNull<AudioBufferList>|
              -> Status {
            // SAFETY: the engine calls this with its own flag and buffer list, valid for the call.
            catch_unwind(AssertUnwindSafe(|| unsafe { realtime.render(is_silence, frame_count, output) })).unwrap_or(NO_ERR)
        },
    );
    // SAFETY: the node copies the block, which owns all it uses.
    unsafe { AVAudioSourceNode::initWithFormat_renderBlock(AVAudioSourceNode::alloc(), format, RcBlock::as_ptr(&render)) }
}

/// The node the engine hands the microphone's sound to. Its block runs on the audio I/O thread.
fn sink_node(realtime: Arc<RealTime>) -> Retained<AVAudioSinkNode> {
    let receive =
        RcBlock::new(move |_timestamp: NonNull<AudioTimeStamp>, frame_count: AVAudioFrameCount, input: NonNull<AudioBufferList>| -> Status {
            // SAFETY: the engine calls this with its own buffer list, valid for the call.
            catch_unwind(AssertUnwindSafe(|| unsafe { realtime.capture(frame_count, input) })).unwrap_or(NO_ERR)
        });
    // SAFETY: the node copies the block, which owns all it uses.
    unsafe { AVAudioSinkNode::initWithReceiverBlock(AVAudioSinkNode::alloc(), RcBlock::as_ptr(&receive)) }
}

// MARK: Microphone → packets

/// Takes what the microphone has left in the FIFO, brings it to the wire's sample rate and
/// cuts it into packets.
struct MicDrain {
    fifo: Arc<SampleFifo>,
    packetizer: PcmPacketizer,
    /// Where the FIFO is emptied to: as long as the FIFO, so that one `pop` takes all there is.
    drained: Box<[f32]>,
    /// There when the microphone does not record at the wire's rate.
    converter: Option<Retained<AVAudioConverter>>,
    /// (PCM packet, timestamp).
    on_packet: Box<PacketHandler>,
}

impl MicDrain {
    fn new(fifo: Arc<SampleFifo>, on_packet: Box<PacketHandler>) -> Self {
        Self { fifo, packetizer: PcmPacketizer::new(1), drained: vec![0.0; MIC_FIFO_SAMPLES].into_boxed_slice(), converter: None, on_packet }
    }

    /// The rate the microphone records at from now on.
    fn set_input_rate(&mut self, rate: f64) {
        self.converter = None;
        if rate != AudioWire::SAMPLE_RATE
            && let (Some(from), Some(to)) = (standard_format(rate, 1), standard_format(AudioWire::SAMPLE_RATE, 1))
        {
            // SAFETY: an initialiser given two formats; nil if it cannot convert between them.
            self.converter = unsafe { AVAudioConverter::initFromFormat_toFormat(AVAudioConverter::alloc(), &from, &to) };
        }
    }

    /// Forget what has been recorded and not yet sent.
    fn reset(&mut self) {
        self.fifo.clear();
        self.packetizer.reset();
    }

    fn drain(&mut self) {
        let count = self.fifo.pop(&mut self.drained);
        if count == 0 {
            return;
        }
        let drained = &self.drained[..count];
        let on_packet = &*self.on_packet;
        let Some(converter) = &self.converter else {
            self.packetizer.append_interleaved(drained, on_packet);
            return;
        };
        autoreleasepool(|_| {
            // SAFETY: the converter and the buffers made here are used by this thread alone,
            // for the length of this call. The formats are mono float (`set_input_rate`),
            // so a buffer's first channel is `frameCapacity` samples of `f32`.
            unsafe {
                let (in_format, out_format) = (converter.inputFormat(), converter.outputFormat());
                let frames = count as AVAudioFrameCount;
                let Some(input) = AVAudioPCMBuffer::initWithPCMFormat_frameCapacity(AVAudioPCMBuffer::alloc(), &in_format, frames) else {
                    return;
                };
                input.setFrameLength(frames);
                let channels = input.floatChannelData();
                if channels.is_null() {
                    return;
                }
                ptr::copy_nonoverlapping(drained.as_ptr(), (*channels).as_ptr(), count);

                let capacity = (count as f64 * out_format.sampleRate() / in_format.sampleRate()) as AVAudioFrameCount + 32;
                let Some(output) = AVAudioPCMBuffer::initWithPCMFormat_frameCapacity(AVAudioPCMBuffer::alloc(), &out_format, capacity) else {
                    return;
                };
                let consumed = Cell::new(false);
                let source = input.clone();
                let supply = RcBlock::new(move |_packets: AVAudioPacketCount, status: NonNull<AVAudioConverterInputStatus>| -> *mut AVAudioBuffer {
                    if consumed.replace(true) {
                        status.write(AVAudioConverterInputStatus::NoDataNow);
                        return ptr::null_mut();
                    }
                    status.write(AVAudioConverterInputStatus::HaveData);
                    let buffer: &AVAudioBuffer = &source;
                    ptr::from_ref(buffer).cast_mut()
                });
                converter.convertToBuffer_error_withInputFromBlock(&output, None, RcBlock::as_ptr(&supply));

                let produced = output.frameLength() as usize;
                let channels = output.floatChannelData();
                if produced > 0 && !channels.is_null() {
                    let converted = std::slice::from_raw_parts((*channels).as_ptr().cast_const(), produced);
                    self.packetizer.append_interleaved(converted, on_packet);
                }
            }
        });
    }
}

thread_local! {
    /// On a microphone timer's thread: whose microphone it drains.
    static DRAINS: Cell<*const Mutex<MicDrain>> = const { Cell::new(ptr::null()) };
}

/// The 5 ms timer that drains the microphone, on a thread of its own.
///
/// (In Swift a strict dispatch timer on the work queue. Here the work thread has no timers, so
/// the drain has its own thread, which exists exactly as long as that timer would: started
/// after the engine, and gone before the engine is taken apart.)
struct MicTimer {
    stop: mpsc::Sender<()>,
    thread: JoinHandle<()>,
}

impl MicTimer {
    /// Drains at once, then every 5 ms.
    fn start(mic: Arc<Mutex<MicDrain>>) -> Self {
        let (stop, stopped) = mpsc::channel::<()>();
        let thread = std::thread::Builder::new()
            .name("remotemac.viewer.audio.mic".to_string())
            .spawn(move || {
                user_interactive();
                DRAINS.set(Arc::as_ptr(&mic));
                let mut next = Instant::now();
                loop {
                    {
                        let mut mic = lock(&mic);
                        if contained("the microphone drain", || mic.drain()).is_none() {
                            mic.packetizer.reset();
                        }
                    }
                    next += MIC_DRAIN_INTERVAL;
                    let now = Instant::now();
                    if now > next {
                        // Fallen behind: as with a dispatch timer, one firing (at once)
                        // stands for all those missed, and the schedule is kept.
                        let missed = (now - next).as_nanos() / MIC_DRAIN_INTERVAL.as_nanos();
                        next += MIC_DRAIN_INTERVAL * missed as u32;
                    }
                    match stopped.recv_timeout(next.saturating_duration_since(now)) {
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                        // Told to stop, or nobody is left to tell.
                        _ => break,
                    }
                }
            })
            .expect("a thread for the microphone");
        Self { stop, thread }
    }

    /// Returns when the last drain is over: nothing is packetised after this.
    /// (Wakes the thread if it is waiting, so this takes no longer than a drain in progress.)
    fn stop(self) {
        let _ = self.stop.send(());
        let _ = self.thread.join();
    }
}

// MARK: The engine

/// What the work thread keeps.
struct EngineState {
    engine: Option<Retained<AVAudioEngine>>,
    source_node: Option<Retained<AVAudioSourceNode>>,
    sink_node: Option<Retained<AVAudioSinkNode>>,
    mic_timer: Option<MicTimer>,
    observer: Option<Retained<ProtocolObject<dyn NSObjectProtocol>>>,
    running: bool,
    mic_wanted: bool,
    echo_cancellation: bool,
}

// SAFETY: the engine and its nodes are used by one thread at a time: everything that touches
// them does so on the work thread, holding the mutex this is kept in. Releasing them from
// another thread (the last owner going away) is what any reference-counted object allows.
unsafe impl Send for EngineState {}

struct AudioInner {
    realtime: Arc<RealTime>,
    mic: Arc<Mutex<MicDrain>>,
    state: Mutex<EngineState>,
    mic_running: AtomicBool,
    /// How many times the engine has been built.
    rebuilds: AtomicU64,
    /// Called on the main thread when the microphone actually starts / stops.
    on_mic_state: Box<dyn Fn(bool) + Send + Sync>,
    /// The Swift's serial work queue.
    worker: Worker,
}

impl AudioInner {
    /// Do `work` with the engine's state. (Work thread.)
    fn work<R>(self: &Arc<Self>, work: impl FnOnce(&Arc<Self>, &mut EngineState) -> R) -> Option<R> {
        let mut state = lock(&self.state);
        contained("the viewer's audio", || autoreleasepool(|_| work(self, &mut state)))
    }

    /// Do `work` on the work thread, after everything given before it. Returns at once.
    fn later(self: &Arc<Self>, work: impl FnOnce(&Arc<Self>, &mut EngineState) + Send + 'static) {
        let inner = self.clone();
        self.worker.run(move || {
            inner.work(work);
        });
    }

    /// Tell whoever listens, on the main thread, if this is still there by then.
    fn report_mic_state(self: &Arc<Self>, on: bool) {
        let inner = Arc::downgrade(self);
        on_main(move || {
            if let Some(inner) = inner.upgrade() {
                contained("the microphone state callback", || (inner.on_mic_state)(on));
            }
        });
    }

    /// (Work thread.)
    fn teardown_engine(self: &Arc<Self>, state: &mut EngineState) {
        if let Some(observer) = state.observer.take() {
            let observer: &AnyObject = (*observer).as_ref();
            // SAFETY: the token `addObserverForName…` returned, removed once.
            unsafe { NSNotificationCenter::defaultCenter().removeObserver(observer) };
        }
        if let Some(timer) = state.mic_timer.take() {
            timer.stop();
        }
        if let Some(engine) = &state.engine {
            // SAFETY: the engine is this thread's to use; stopping one that is not running does nothing.
            unsafe { engine.stop() };
        }
        if self.mic_running.swap(false, Ordering::Relaxed) {
            self.report_mic_state(false);
        }
        lock(&self.mic).reset();
    }

    /// (Work thread.)
    fn rebuild(self: &Arc<Self>, state: &mut EngineState) {
        self.teardown_engine(state);
        self.rebuilds.fetch_add(1, Ordering::Relaxed);
        // A fresh engine each time: toggling voice processing on a used engine is unreliable.
        // SAFETY: makes an engine; it is this thread's alone.
        let engine = unsafe { AVAudioEngine::new() };
        state.source_node = None;
        state.sink_node = None;
        state.engine = Some(engine.clone());
        let Some(format) = standard_format(AudioWire::SAMPLE_RATE, 2) else {
            remotemac_core::error!("no audio format for {} Hz stereo", AudioWire::SAMPLE_RATE);
            return;
        };

        // The microphone only when it has been allowed already. Without that the input node
        // is never touched: touching it can itself make the system ask.
        let mut want_mic = state.mic_wanted;
        // SAFETY: reads one of AVFoundation's constants.
        if want_mic && !authorized(unsafe { AVMediaTypeAudio }) {
            want_mic = false;
        }

        if want_mic {
            // Must happen before the graph is built. With this on, the engine's output is the
            // reference signal the canceller subtracts from the microphone.
            // SAFETY: the engine and its input node are this thread's to use, and the engine is stopped.
            unsafe {
                let input = engine.inputNode();
                match input.setVoiceProcessingEnabled_error(state.echo_cancellation) {
                    Ok(()) => {
                        if state.echo_cancellation {
                            input.setVoiceProcessingOtherAudioDuckingConfiguration(AVAudioVoiceProcessingOtherAudioDuckingConfiguration {
                                enableAdvancedDucking: Bool::NO,
                                duckingLevel: AVAudioVoiceProcessingOtherAudioDuckingLevel::Min,
                            });
                        }
                    }
                    Err(error) => remotemac_core::error!("voice processing unavailable: {}", error.localizedDescription()),
                }
            }
        }

        let source = source_node(self.realtime.clone(), &format);
        // SAFETY: the engine, its mixer and its output node are this thread's to use.
        unsafe {
            engine.attachNode(&source);
            engine.connect_to_format(&source, &engine.mainMixerNode(), Some(&format));
            state.source_node = Some(source);
            // Connect the mixer to the output explicitly. With voice processing on, the connection the engine
            // would otherwise make by itself leaves the audio unit unable to initialise (start fails, -10875).
            let output_rate = engine.outputNode().outputFormatForBus(0).sampleRate();
            if let Some(output_format) = standard_format(if output_rate > 0.0 { output_rate } else { AudioWire::SAMPLE_RATE }, 2) {
                engine.connect_to_format(&engine.mainMixerNode(), &engine.outputNode(), Some(&output_format));
            }
        }

        let mut mic_started = false;
        if want_mic {
            // SAFETY: the engine's input node (only because the microphone is wanted and
            // allowed) and its format are this thread's to use.
            let (input, input_format, input_rate, input_channels) = unsafe {
                let input = engine.inputNode();
                let format = input.outputFormatForBus(0);
                let (rate, channels) = (format.sampleRate(), format.channelCount());
                (input, format, rate, channels)
            };
            if input_rate > 0.0 && input_channels > 0 {
                let sink = sink_node(self.realtime.clone());
                // SAFETY: the engine and its input node are this thread's to use.
                unsafe {
                    engine.attachNode(&sink);
                    engine.connect_to_format(&input, &sink, Some(&input_format));
                }
                state.sink_node = Some(sink);
                lock(&self.mic).set_input_rate(input_rate);
                mic_started = true;
            }
        }

        // SAFETY: the engine is this thread's to use.
        unsafe {
            engine.prepare();
            if let Err(error) = engine.startAndReturnError() {
                remotemac_core::error!("audio engine failed to start: {}", error.localizedDescription());
                return;
            }
        }
        self.realtime.playback.reset();

        if mic_started {
            state.mic_timer = Some(MicTimer::start(self.mic.clone()));
            self.mic_running.store(true, Ordering::Relaxed);
            self.report_mic_state(true);
        }

        // Headphones plugged in, AirPods connected, default device changed…
        let inner = Arc::downgrade(self);
        let changed = RcBlock::new(move |_notification: NonNull<NSNotification>| {
            // (On a queue of the engine's own, which must not be where the engine is taken
            // apart or released: nothing is done here but asking for it later.)
            let inner = inner.clone();
            contained("the audio configuration observer", move || AudioInner::rebuild_after_configuration_change(inner));
        });
        let object: &AnyObject = &engine;
        // SAFETY: the name is AVFAudio's constant; the centre copies the block, which owns all it uses.
        state.observer = Some(unsafe {
            NSNotificationCenter::defaultCenter().addObserverForName_object_queue_usingBlock(
                Some(AVAudioEngineConfigurationChangeNotification),
                Some(object),
                None,
                &changed,
            )
        });
    }

    /// 0.3 s from now, on the work thread: build the engine again, if this is still there and
    /// still playing.
    fn rebuild_after_configuration_change(inner: Weak<Self>) {
        let queue = DispatchQueue::global_queue(GlobalQueueIdentifier::QualityOfService(DispatchQoS::UserInteractive));
        let _ = queue.after(DispatchTime::NOW.time(CONFIGURATION_CHANGE_DELAY_NANOS), move || {
            let Some(inner) = inner.upgrade() else { return };
            inner.later(|inner, state| {
                if state.running {
                    inner.rebuild(state);
                }
            });
        });
    }
}

/// The viewer's sound: plays a host's system audio and (when wanted) captures the local
/// microphone to send back.
///
/// Both run in one audio engine so that Apple's voice processing can cancel the host audio
/// coming out of the speakers from what the microphone picks up — otherwise people on a call
/// would hear themselves echoed back through this Mac.
pub struct ViewerAudio {
    inner: Arc<AudioInner>,
}

impl ViewerAudio {
    /// `on_mic_packet`: a packet of microphone sound as it goes on the wire (16-bit PCM, mono,
    /// see `PcmPacketizer`) and its timestamp; called on a thread of this object's own.
    /// `on_mic_state`: the microphone really started or stopped; called on the main thread.
    pub fn new(on_mic_packet: impl Fn(&[u8], u32) + Send + Sync + 'static, on_mic_state: impl Fn(bool) + Send + Sync + 'static) -> Self {
        let realtime = Arc::new(RealTime::new());
        let mic = Arc::new(Mutex::new(MicDrain::new(realtime.mic_fifo.clone(), Box::new(on_mic_packet))));
        let inner = Arc::new(AudioInner {
            realtime,
            mic,
            state: Mutex::new(EngineState {
                engine: None,
                source_node: None,
                sink_node: None,
                mic_timer: None,
                observer: None,
                running: false,
                mic_wanted: false,
                echo_cancellation: true,
            }),
            mic_running: AtomicBool::new(false),
            rebuilds: AtomicU64::new(0),
            on_mic_state: Box::new(on_mic_state),
            worker: Worker::new("remotemac.viewer.audio"),
        });
        inner.worker.run(user_interactive);
        Self { inner }
    }

    /// Where the host's sound is put to be played (stereo, 35 ms target).
    pub fn playback(&self) -> Arc<AudioJitterBuffer> {
        self.inner.realtime.playback.clone()
    }

    /// Start playing (and recording, if the microphone is wanted). Returns at once. Any thread.
    pub fn start(&self) {
        self.inner.later(|inner, state| {
            state.running = true;
            inner.rebuild(state);
        });
    }

    /// Stop. Waits until the engine has stopped. Any thread.
    pub fn stop(&self) {
        let stop = |inner: &Arc<AudioInner>, state: &mut EngineState| {
            state.running = false;
            inner.teardown_engine(state);
        };
        if DRAINS.get() == Arc::as_ptr(&self.inner.mic) {
            // Called from `on_mic_packet`: stopping waits for the microphone's thread to
            // finish, and this is that thread. (The Swift would wait for itself for ever.)
            // The engine is stopped as soon as the callback has returned instead.
            self.inner.later(stop);
            return;
        }
        let inner = self.inner.clone();
        self.inner.worker.run_sync(move || {
            inner.work(stop);
        });
    }

    /// Turn the microphone on or off. Rebuilds the engine because voice processing can only
    /// be switched while it is stopped. Never asks for permission: without it the microphone
    /// stays off. Any thread.
    pub fn set_microphone(&self, enabled: bool, echo_cancellation: bool) {
        self.inner.later(move |inner, state| {
            if enabled == state.mic_wanted && echo_cancellation == state.echo_cancellation {
                return;
            }
            state.mic_wanted = enabled;
            state.echo_cancellation = echo_cancellation;
            if state.running {
                inner.rebuild(state);
            }
        });
    }

    /// Play nothing, without stopping.
    pub fn set_muted(&self, muted: bool) {
        self.inner.realtime.muted.store(muted, Ordering::Relaxed);
    }

    pub fn is_microphone_running(&self) -> bool {
        self.inner.mic_running.load(Ordering::Relaxed)
    }
}

impl Drop for ViewerAudio {
    fn drop(&mut self) {
        self.stop();
    }
}

/// For tests: a look at the engine.
#[doc(hidden)]
impl ViewerAudio {
    /// How many times the engine has asked for sound to play.
    pub fn renders(&self) -> u64 {
        self.inner.realtime.renders.load(Ordering::Relaxed)
    }

    /// How many times the engine has been built.
    pub fn rebuilds(&self) -> u64 {
        self.inner.rebuilds.load(Ordering::Relaxed)
    }

    /// Whether the engine is running, once the work thread has done all it was given.
    pub fn is_engine_running(&self) -> bool {
        let inner = self.inner.clone();
        self.inner
            .worker
            .run_sync(move || {
                // SAFETY: the engine is the work thread's to use, and this is the work thread.
                inner.work(|_, state| state.engine.as_ref().is_some_and(|engine| unsafe { engine.isRunning() }))
            })
            .unwrap_or(false)
    }

    /// Say what the engine says when the device it plays on changes.
    pub fn post_configuration_change(&self) {
        let inner = self.inner.clone();
        self.inner.worker.run_sync(move || {
            inner.work(|_, state| {
                if let Some(engine) = &state.engine {
                    let object: &AnyObject = engine;
                    // SAFETY: posts AVFAudio's notification name with a live object.
                    unsafe {
                        NSNotificationCenter::defaultCenter().postNotificationName_object(AVAudioEngineConfigurationChangeNotification, Some(object))
                    };
                }
            });
        });
    }
}

// MARK: Camera

/// A camera on this Mac.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CameraDevice {
    pub id: String,
    pub name: String,
}

define_class!(
    // SAFETY:
    // - `NSObject` has no subclassing requirements.
    // - `FrameDelegate` does not implement `Drop`.
    #[unsafe(super(NSObject))]
    #[ivars = FrameHandler]
    struct FrameDelegate;

    unsafe impl NSObjectProtocol for FrameDelegate {}

    unsafe impl AVCaptureVideoDataOutputSampleBufferDelegate for FrameDelegate {
        #[unsafe(method(captureOutput:didOutputSampleBuffer:fromConnection:))]
        fn capture_output(&self, _output: Option<&AVCaptureOutput>, sample_buffer: &CMSampleBuffer, _connection: Option<&AVCaptureConnection>) {
            contained("the camera frame callback", || {
                // SAFETY: a valid sample buffer for the length of this call.
                let Some(buffer) = (unsafe { sample_buffer.image_buffer() }) else { return };
                (self.ivars())(PixelBuffer::new(buffer), Clock::now_micros());
            });
        }
    }
);

impl FrameDelegate {
    fn new(on_frame: FrameHandler) -> Retained<Self> {
        let this = Self::alloc().set_ivars(on_frame);
        // SAFETY: `NSObject`'s `init`, with the instance variables set.
        unsafe { msg_send![super(this), init] }
    }
}

/// What the camera's queue keeps.
struct CameraState {
    /// Made the first time the camera is started with permission to use it.
    session: Option<Retained<AVCaptureSession>>,
    output: Option<Retained<AVCaptureVideoDataOutput>>,
    delegate: Option<Retained<FrameDelegate>>,
    configured: bool,
}

// SAFETY: the session and what hangs off it are used by one thread at a time: everything that
// touches them does so on the camera's serial queue, holding the mutex this is kept in.
unsafe impl Send for CameraState {}

struct CameraInner {
    queue: DispatchRetained<DispatchQueue>,
    state: Mutex<CameraState>,
    running: AtomicBool,
    /// (pixel buffer, capture time in micros). Called on the camera queue.
    on_frame: FrameHandler,
}

fn unique_id(device: &AVCaptureDevice) -> String {
    // SAFETY: reads a property of a live device.
    unsafe { device.uniqueID() }.to_string()
}

fn localized_name(device: &AVCaptureDevice) -> String {
    // SAFETY: reads a property of a live device.
    unsafe { device.localizedName() }.to_string()
}

/// Real cameras only: never our own virtual camera (possible when one Mac runs both roles).
fn capture_devices() -> Vec<Retained<AVCaptureDevice>> {
    // SAFETY: AVFoundation's constants and class methods, given what they are declared to take.
    // (External and Continuity cameras are device types of macOS 14, which is the oldest
    // system RemoteMac runs on.)
    let found = unsafe {
        let types =
            NSArray::from_slice(&[AVCaptureDeviceTypeBuiltInWideAngleCamera, AVCaptureDeviceTypeExternal, AVCaptureDeviceTypeContinuityCamera]);
        AVCaptureDeviceDiscoverySession::discoverySessionWithDeviceTypes_mediaType_position(
            &types,
            AVMediaTypeVideo,
            AVCaptureDevicePosition::Unspecified,
        )
        .devices()
    };
    found
        .to_vec()
        .into_iter()
        .filter(|device| unique_id(device) != VirtualCameraConstants::DEVICE_UID && !localized_name(device).starts_with("RemoteMac"))
        .collect()
}

/// What the video output is asked for: 420v, which is what the encoder takes.
fn video_settings() -> Retained<NSDictionary<NSString, AnyObject>> {
    // SAFETY: Core Video's constant, a `CFString`, which is toll-free bridged: it is an `NSString`.
    let key: &NSString = unsafe { &*ptr::from_ref::<CFString>(kCVPixelBufferPixelFormatTypeKey).cast::<NSString>() };
    let format = NSNumber::numberWithUnsignedInt(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange);
    let format: &AnyObject = &format;
    NSDictionary::from_slices(&[key], &[format])
}

impl CameraInner {
    /// (Camera queue.) Whether the camera is running now.
    fn start(&self, device_id: Option<&str>) -> bool {
        // SAFETY: reads one of AVFoundation's constants.
        if !authorized(unsafe { AVMediaTypeVideo }) {
            return false;
        }
        let mut state = lock(&self.state);
        // SAFETY: makes a session; it is this queue's alone.
        let session = state.session.get_or_insert_with(|| unsafe { AVCaptureSession::new() }).clone();
        if !state.configured {
            let devices = capture_devices();
            // The one asked for; or the system's default, if it is a real camera; or the first there is.
            let chosen = device_id
                .and_then(|id| devices.iter().find(|device| unique_id(device) == id))
                .or_else(|| {
                    // SAFETY: a class method given AVFoundation's constant.
                    let default = unique_id(&*unsafe { AVCaptureDevice::defaultDeviceWithMediaType(AVMediaTypeVideo?) }?);
                    devices.iter().find(|device| unique_id(device) == default)
                })
                .or_else(|| devices.first());
            let Some(device) = chosen else { return false };
            // SAFETY: an initialiser given a live device. (Permission was checked above: this does not ask.)
            let Ok(input) = (unsafe { AVCaptureDeviceInput::initWithDevice_error(AVCaptureDeviceInput::alloc(), device) }) else {
                return false;
            };
            let delegate = state.delegate.get_or_insert_with(|| FrameDelegate::new(self.on_frame.clone())).clone();
            // SAFETY: the session, the input and the output are this queue's to use; every
            // `beginConfiguration` is followed by its `commitConfiguration`.
            unsafe {
                session.beginConfiguration();
                if session.canSetSessionPreset(AVCaptureSessionPreset1920x1080) {
                    session.setSessionPreset(AVCaptureSessionPreset1920x1080);
                } else if session.canSetSessionPreset(AVCaptureSessionPreset1280x720) {
                    session.setSessionPreset(AVCaptureSessionPreset1280x720);
                }
                if !session.canAddInput(&input) {
                    session.commitConfiguration();
                    return false;
                }
                session.addInput(&input);
                let output = AVCaptureVideoDataOutput::new();
                output.setVideoSettings(Some(&video_settings()));
                output.setAlwaysDiscardsLateVideoFrames(true);
                output.setSampleBufferDelegate_queue(Some(ProtocolObject::from_ref(&*delegate)), Some(&self.queue));
                if !session.canAddOutput(&output) {
                    session.commitConfiguration();
                    return false;
                }
                session.addOutput(&output);
                session.commitConfiguration();
                state.output = Some(output);
            }
            state.configured = true;
        }
        // SAFETY: the session is this queue's to use.
        let running = unsafe {
            session.startRunning();
            session.isRunning()
        };
        self.running.store(running, Ordering::Relaxed);
        running
    }

    /// (Camera queue.)
    fn stop(&self) {
        let state = lock(&self.state);
        if let Some(session) = &state.session {
            // SAFETY: the session is this queue's to use.
            unsafe {
                if session.isRunning() {
                    session.stopRunning();
                }
            }
        }
        self.running.store(false, Ordering::Relaxed);
    }

    /// (Camera queue.) The capturer is gone: stop, and let go of the session here, where no
    /// frame can be on its way to the delegate.
    fn shut_down(&self) {
        self.stop();
        let mut state = lock(&self.state);
        if let Some(output) = state.output.take() {
            // SAFETY: the output is this queue's to use; no delegate is one it may have.
            unsafe { output.setSampleBufferDelegate_queue(None, None) };
        }
        state.session = None;
        state.delegate = None;
        state.configured = false;
    }
}

/// Captures this Mac's camera for the host's virtual camera.
pub struct CameraCapturer {
    inner: Arc<CameraInner>,
}

impl CameraCapturer {
    /// `on_frame`: a frame and when it was captured (µs on `remotemac_core::Clock`); called on
    /// the camera's thread.
    pub fn new(on_frame: impl Fn(PixelBuffer, u64) + Send + Sync + 'static) -> Self {
        let attributes = DispatchQueueAttr::with_qos_class(DispatchQueueAttr::SERIAL, DispatchQoS::UserInitiated, 0);
        Self {
            inner: Arc::new(CameraInner {
                queue: DispatchQueue::new("remotemac.viewer.camera", Some(&attributes)),
                state: Mutex::new(CameraState { session: None, output: None, delegate: None, configured: false }),
                running: AtomicBool::new(false),
                on_frame: Arc::new(on_frame),
            }),
        }
    }

    /// Real cameras only: never RemoteMac's own virtual camera (possible when one Mac is both
    /// host and viewer).
    pub fn available_devices() -> Vec<CameraDevice> {
        autoreleasepool(|_| capture_devices().iter().map(|device| CameraDevice { id: unique_id(device), name: localized_name(device) }).collect())
    }

    /// Start the camera with this id (`None`, or one that is not there: the system's default,
    /// or else the first). `completion` is told whether it is running, on the camera's thread.
    /// Never asks for permission: without it, `completion(false)`.
    pub fn start(&self, device_id: Option<&str>, completion: impl FnOnce(bool) + Send + 'static) {
        let inner = self.inner.clone();
        let device_id = device_id.map(str::to_owned);
        self.inner.queue.exec_async(move || {
            let running = contained("starting the camera", || autoreleasepool(|_| inner.start(device_id.as_deref()))).unwrap_or(false);
            contained("the camera start callback", || completion(running));
        });
    }

    pub fn stop(&self) {
        let inner = self.inner.clone();
        self.inner.queue.exec_async(move || {
            contained("stopping the camera", || inner.stop());
        });
    }

    pub fn is_running(&self) -> bool {
        self.inner.running.load(Ordering::Relaxed)
    }
}

impl Drop for CameraCapturer {
    /// In Swift the session goes when the capturer does, and a session that goes stops
    /// capturing. Here what is left of the capturer may be let go of on any thread, so the
    /// session is stopped and released on the camera's queue, after whatever is still to be
    /// done there.
    fn drop(&mut self) {
        let inner = self.inner.clone();
        self.inner.queue.exec_async(move || {
            contained("closing the camera", || inner.shut_down());
        });
    }
}

const _: () = {
    const fn send_and_sync<T: Send + Sync>() {}
    send_and_sync::<ViewerAudio>();
    send_and_sync::<CameraCapturer>();
};

/// The parts that can be tried without a microphone, a camera or a sound coming out: what the
/// engine's blocks do with the buffers they are given, the microphone's way from the FIFO to
/// packets, and the camera's delegate. (`cargo test -p remotemac-macos --lib uplink`. What
/// needs the engine running is in `tests/uplink.rs`.)
#[cfg(test)]
mod tests {
    use objc2::{ClassType, ProtocolType, sel};
    use objc2_avf_audio::{AVAudioIONode, AVAudioInputNode};
    use objc2_core_foundation::CFRetained;
    use objc2_core_media::{CMSampleTimingInfo, CMVideoFormatDescription, CMVideoFormatDescriptionCreateForImageBuffer, kCMTimeInvalid, kCMTimeZero};
    use objc2_core_video::{CVPixelBuffer, CVPixelBufferCreate};
    use objc2_foundation::NSError;

    use super::*;

    /// What the engine does with the render block when it wants `left.len()` frames in these
    /// buffers. Returns whether the block said they hold silence.
    fn render(realtime: &RealTime, left: &mut [f32], right: Option<&mut [f32]>) -> bool {
        #[repr(C)]
        struct TwoBuffers {
            count: u32,
            buffers: [AudioBuffer; 2],
        }
        let buffer =
            |samples: &mut [f32]| AudioBuffer { mNumberChannels: 1, mDataByteSize: size_of_val(samples) as u32, mData: samples.as_mut_ptr().cast() };
        let frames = left.len() as AVAudioFrameCount;
        let mut list = TwoBuffers { count: 1, buffers: [buffer(left); 2] };
        if let Some(right) = right {
            list.count = 2;
            list.buffers[1] = buffer(right);
        }
        let mut silence = Bool::NO;
        // SAFETY: laid out as an `AudioBufferList` with room for two buffers, which are the
        // caller's exclusive slices, with their own lengths.
        unsafe { realtime.render(NonNull::from(&mut silence), frames, NonNull::from(&mut list).cast()) };
        silence.as_bool()
    }

    /// What the engine does with the sink block when the microphone has recorded `samples`.
    fn capture(realtime: &RealTime, samples: &[f32]) {
        let mut list = AudioBufferList {
            mNumberBuffers: 1,
            mBuffers: [AudioBuffer { mNumberChannels: 1, mDataByteSize: size_of_val(samples) as u32, mData: samples.as_ptr().cast_mut().cast() }],
        };
        // SAFETY: one buffer, the caller's slice with its own length; it is only read.
        unsafe { realtime.capture(samples.len() as AVAudioFrameCount, NonNull::from(&mut list)) };
    }

    type Packets = Arc<Mutex<Vec<(Vec<u8>, u32, Instant)>>>;

    /// The microphone's side of a `ViewerAudio`, and the packets it hands over.
    fn microphone() -> (RealTime, MicDrain, Packets) {
        let realtime = RealTime::new();
        let packets = Packets::default();
        let sink = packets.clone();
        let drain =
            MicDrain::new(realtime.mic_fifo.clone(), Box::new(move |data, timestamp| lock(&sink).push((data.to_vec(), timestamp, Instant::now()))));
        (realtime, drain, packets)
    }

    /// A sample as the packetizer puts it on the wire.
    fn wire(v: f32) -> i16 {
        (v * 32767.0).round().clamp(-32768.0, 32767.0) as i16
    }

    fn samples_of(packets: &Packets) -> Vec<i16> {
        lock(packets).iter().flat_map(|(data, _, _)| data.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect::<Vec<_>>()).collect()
    }

    fn sizes_and_timestamps(packets: &Packets) -> Vec<(usize, u32)> {
        lock(packets).iter().map(|(data, timestamp, _)| (data.len(), *timestamp)).collect()
    }

    /// The stereo frame the tests play at position `i`: exact in `f32`, and different on each side.
    fn frame(i: usize) -> (f32, f32) {
        (i as f32 / 4096.0, -(i as f32) / 8192.0)
    }

    #[test]
    fn render_splits_the_channels_or_mixes_them_down() {
        let realtime = RealTime::new();

        // Nothing to play yet: the jitter buffer's silence, which the block does not flag.
        let (mut left, mut right) = (vec![9.0f32; 256], vec![9.0f32; 256]);
        assert!(!render(&realtime, &mut left, Some(&mut right)));
        assert!(left.iter().chain(&right).all(|&v| v == 0.0));

        // Exactly the 35 ms it waits for (7 packets of 5 ms), so that it plays at unity from the first frame.
        for seq in 0..7usize {
            let packet: Vec<f32> = (0..240).flat_map(|k| <[f32; 2]>::from(frame(seq * 240 + k))).collect();
            realtime.playback.push_f32(seq as u32, &packet);
        }

        let (mut left, mut right) = (vec![9.0f32; 512], vec![9.0f32; 512]);
        assert!(!render(&realtime, &mut left, Some(&mut right)));
        for i in 0..512 {
            assert_eq!((left[i], right[i]), frame(i), "stereo frame {i}");
        }

        // One buffer only: the two sides averaged.
        let mut mono = vec![9.0f32; 256];
        assert!(!render(&realtime, &mut mono, None));
        for (i, &v) in mono.iter().enumerate() {
            let (l, r) = frame(512 + i);
            assert_eq!(v, (l + r) * 0.5, "mono frame {i}");
        }

        // Muted: zeroes, flagged as silence, and nothing taken from what is waiting.
        realtime.muted.store(true, Ordering::Relaxed);
        let waiting = realtime.playback.stats().buffered_ms;
        let (mut left, mut right) = (vec![9.0f32; 128], vec![9.0f32; 128]);
        assert!(render(&realtime, &mut left, Some(&mut right)));
        assert!(left.iter().chain(&right).all(|&v| v == 0.0));
        assert_eq!(realtime.playback.stats().buffered_ms, waiting);

        // And on from where it was.
        realtime.muted.store(false, Ordering::Relaxed);
        assert!(!render(&realtime, &mut left, Some(&mut right)));
        for i in 0..128 {
            assert_eq!((left[i], right[i]), frame(768 + i), "stereo frame {i} after the mute");
        }
        assert_eq!(realtime.renders.load(Ordering::Relaxed), 5);
        assert!(!realtime.rendering.load(Ordering::Relaxed));
    }

    #[test]
    fn render_fills_at_most_8192_frames() {
        let realtime = RealTime::new();
        let (mut left, mut right) = (vec![9.0f32; 9000], vec![9.0f32; 9000]);
        assert!(!render(&realtime, &mut left, Some(&mut right)));
        for side in [&left, &right] {
            assert!(side[..8192].iter().all(|&v| v == 0.0));
            assert!(side[8192..].iter().all(|&v| v == 9.0), "past 8192 frames is left as it was");
        }
        // Muted, the whole of each buffer is cleared.
        realtime.muted.store(true, Ordering::Relaxed);
        assert!(render(&realtime, &mut left, Some(&mut right)));
        assert!(left.iter().chain(&right).all(|&v| v == 0.0));
    }

    #[test]
    fn render_leaves_the_scratch_buffer_to_whoever_has_it() {
        let realtime = RealTime::new();
        realtime.rendering.store(true, Ordering::Relaxed);
        let (mut left, mut right) = (vec![9.0f32; 64], vec![9.0f32; 64]);
        assert!(render(&realtime, &mut left, Some(&mut right)));
        assert!(left.iter().chain(&right).all(|&v| v == 0.0));
        assert!(realtime.rendering.load(Ordering::Relaxed), "it is still the other's");
    }

    #[test]
    fn microphone_samples_become_packets() {
        let (realtime, mut drain, packets) = microphone();
        let ramp: Vec<f32> = (0..580).map(|i| (i as f32 - 290.0) / 300.0).collect();
        capture(&realtime, &ramp[..100]);
        capture(&realtime, &ramp[100..]);
        assert!(lock(&packets).is_empty(), "nothing is packetised until the timer drains");

        drain.drain();
        assert_eq!(sizes_and_timestamps(&packets), [(480, 0), (480, 240)]);
        assert_eq!(samples_of(&packets), ramp[..480].iter().map(|&v| wire(v)).collect::<Vec<_>>());

        // Nothing recorded: nothing happens.
        drain.drain();
        assert_eq!(lock(&packets).len(), 2);

        // The 100 samples left over go out with what comes next.
        capture(&realtime, &ramp[..140]);
        drain.drain();
        assert_eq!(sizes_and_timestamps(&packets), [(480, 0), (480, 240), (480, 480)]);
        assert_eq!(samples_of(&packets), ramp.iter().chain(&ramp[..140]).map(|&v| wire(v)).collect::<Vec<_>>());

        // Taking the engine apart forgets what was recorded and not yet sent.
        capture(&realtime, &ramp[..300]);
        drain.drain();
        capture(&realtime, &ramp[..50]);
        drain.reset();
        capture(&realtime, &[0.5; 240]);
        drain.drain();
        assert_eq!(sizes_and_timestamps(&packets), [(480, 0), (480, 240), (480, 480), (480, 720), (480, 960)]);
        assert!(samples_of(&packets)[960..].iter().all(|&v| v == wire(0.5)));
    }

    #[test]
    fn a_microphone_at_another_rate_is_converted() {
        let (realtime, mut drain, packets) = microphone();
        drain.set_input_rate(44_100.0);
        assert!(drain.converter.is_some());
        // A second of 441 Hz as a 44.1 kHz microphone records it, 10 ms at a time, drained as it comes.
        let tone: Vec<f32> = (0..44_100).map(|i| 0.5 * (std::f32::consts::TAU * 441.0 * i as f32 / 44_100.0).sin()).collect();
        for chunk in tone.chunks(441) {
            capture(&realtime, chunk);
            drain.drain();
        }
        let converted = samples_of(&packets);
        println!("44.1 kHz: {} samples in, {} out in {} packets", tone.len(), converted.len(), lock(&packets).len());
        // A second's worth at 48 kHz, less what the converter and the last unfinished packet hold back.
        assert!((47_000..=48_000).contains(&converted.len()), "{} samples", converted.len());
        assert_eq!(sizes_and_timestamps(&packets), (0..lock(&packets).len()).map(|n| (480, n as u32 * 240)).collect::<Vec<_>>());
        // Still 441 Hz, still half scale, and no step where one drain's sound meets the next.
        let steady = &converted[4_800..];
        let crossings = steady.windows(2).filter(|w| w[0] < 0 && w[1] >= 0).count();
        let hertz = crossings as f64 / (steady.len() as f64 / 48_000.0);
        let peak = steady.iter().map(|v| v.unsigned_abs()).max().unwrap();
        let step = steady.windows(2).map(|w| w[1].abs_diff(w[0])).max().unwrap();
        println!("441 Hz at half scale came out as {hertz:.1} Hz, peak {peak} (half scale is 16384), largest step {step} (a clean tone's is 946)");
        assert!((hertz - 441.0).abs() < 3.0, "{hertz} Hz");
        assert!((15_900..=16_900).contains(&peak), "peak {peak}");
        assert!(step < 1_100, "a step of {step} between samples");

        // Back at the wire's rate: straight through again.
        drain.set_input_rate(AudioWire::SAMPLE_RATE);
        assert!(drain.converter.is_none());
        let before = lock(&packets).len();
        capture(&realtime, &[0.25; 480]);
        drain.drain();
        assert_eq!(lock(&packets).len(), before + 2);
        assert!(samples_of(&packets)[(before + 1) * 240..].iter().all(|&v| v == wire(0.25)));
    }

    #[test]
    fn the_timer_drains_every_5_ms_until_it_is_stopped() {
        let (realtime, drain, packets) = microphone();
        let mic = Arc::new(Mutex::new(drain));
        let value = |i: usize| ((i % 2000) as f32 - 1000.0) / 1000.0;
        let done = AtomicBool::new(false);
        let mut at_stop = 0;
        let mut ran = Duration::ZERO;
        std::thread::scope(|scope| {
            // A microphone twice as fast as a real one, so that every drain finds a packet's
            // worth: when the packets come out is then when the timer fired.
            scope.spawn(|| {
                let start = Instant::now();
                let mut sent = 0usize;
                while !done.load(Ordering::Relaxed) {
                    let due = start.elapsed().as_micros() as usize * 96 / 1000;
                    if due > sent {
                        capture(&realtime, &(sent..due).map(value).collect::<Vec<_>>());
                        sent = due;
                    }
                    std::thread::sleep(Duration::from_micros(300));
                }
            });
            let started = Instant::now();
            let timer = MicTimer::start(mic.clone());
            std::thread::sleep(Duration::from_millis(400));
            let asked = Instant::now();
            timer.stop();
            // How long it ran is for the clock to say: a sleep on a busy Mac overruns.
            ran = started.elapsed();
            println!("stopping the timer took {:.2} ms", asked.elapsed().as_secs_f64() * 1000.0);
            at_stop = lock(&packets).len();
            // The microphone goes on recording, and nobody drains it any more.
            std::thread::sleep(Duration::from_millis(60));
            done.store(true, Ordering::Relaxed);
        });
        assert_eq!(lock(&packets).len(), at_stop, "a packet after the timer was stopped");
        // 400 ms at twice the rate is 160 packets, give or take the edges.
        let most = ran.as_micros() as usize * 96 / 240_000 + 1;
        assert!((most - 11..=most).contains(&at_stop), "{at_stop} packets in {:.1} ms", ran.as_secs_f64() * 1000.0);
        assert_eq!(sizes_and_timestamps(&packets), (0..at_stop).map(|n| (480, n as u32 * 240)).collect::<Vec<_>>());
        // Every sample recorded before the stop, once and in order.
        let got = samples_of(&packets);
        assert_eq!(got, (0..got.len()).map(|i| wire(value(i))).collect::<Vec<_>>());
        // Packets of one firing come out together; from one firing to the next it is 5 ms.
        let times: Vec<Instant> = lock(&packets).iter().map(|(_, _, at)| *at).collect();
        let mut gaps: Vec<f64> = times.windows(2).map(|w| (w[1] - w[0]).as_secs_f64() * 1000.0).filter(|&gap| gap > 1.0).collect();
        gaps.sort_by(f64::total_cmp);
        let (least, median, most) = (gaps[0], gaps[gaps.len() / 2], gaps[gaps.len() - 1]);
        println!(
            "{at_stop} packets from {} firings in 400 ms; between firings: least {least:.2} ms, median {median:.2} ms, most {most:.2} ms",
            gaps.len() + 1
        );
        assert!((70..=82).contains(&(gaps.len() + 1)), "{} firings in 400 ms", gaps.len() + 1);
        assert!((4.5..=5.5).contains(&median), "median {median} ms between firings");
    }

    #[test]
    fn stopping_from_the_packet_callback_does_not_wait_for_itself() {
        // The callback lets go of the last `ViewerAudio`, on the microphone's own thread.
        let slot: Arc<Mutex<Option<ViewerAudio>>> = Arc::default();
        let (dropped, was_dropped) = mpsc::channel();
        let taker = slot.clone();
        let audio = ViewerAudio::new(
            move |_, _| {
                let audio = lock(&taker).take();
                if audio.is_some() {
                    drop(audio);
                    let _ = dropped.send(());
                }
            },
            |_| {},
        );
        let inner = Arc::downgrade(&audio.inner);
        let fifo = audio.inner.realtime.mic_fifo.clone();
        // As the work thread leaves things when the engine runs with the microphone on.
        {
            let mut state = lock(&audio.inner.state);
            state.running = true;
            state.mic_timer = Some(MicTimer::start(audio.inner.mic.clone()));
            audio.inner.mic_running.store(true, Ordering::Relaxed);
        }
        *lock(&slot) = Some(audio);
        fifo.push(&[0.0; 240]);
        was_dropped.recv_timeout(Duration::from_secs(5)).expect("dropping it inside the callback to return");
        // And the rest is taken apart behind the callback: the timer, then all of it.
        let deadline = Instant::now() + Duration::from_secs(5);
        while inner.strong_count() > 0 {
            assert!(Instant::now() < deadline, "what was dropped is still there");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn the_microphone_calls_are_there_as_declared() {
        // What cannot be run on a Mac without a microphone to use: at least this system has
        // the methods, taking and returning what they are sent.
        AVAudioEngine::class().verify_sel::<(), *mut AVAudioInputNode>(sel!(inputNode)).unwrap();
        AVAudioIONode::class().verify_sel::<(Bool, *mut *mut NSError), Bool>(sel!(setVoiceProcessingEnabled:error:)).unwrap();
        AVAudioInputNode::class()
            .verify_sel::<(AVAudioVoiceProcessingOtherAudioDuckingConfiguration,), ()>(sel!(setVoiceProcessingOtherAudioDuckingConfiguration:))
            .unwrap();
        // And a sink node takes the block. (Attached to nothing, it records nothing.)
        let realtime = Arc::new(RealTime::new());
        let sink = sink_node(realtime.clone());
        // SAFETY: reads a property of a node that is this thread's alone.
        assert_eq!(unsafe { (sink.numberOfInputs(), sink.numberOfOutputs()) }, (1, 0));
        assert_eq!(Arc::strong_count(&realtime), 2, "the node keeps the block, and the block what it works with");
        drop(sink);
        assert_eq!(Arc::strong_count(&realtime), 1);
    }

    #[test]
    fn the_camera_calls_are_there_as_declared() {
        // The same for the camera: nothing of this runs without permission to use one.
        let session = AVCaptureSession::class();
        session.verify_sel::<(), ()>(sel!(beginConfiguration)).unwrap();
        session.verify_sel::<(), ()>(sel!(commitConfiguration)).unwrap();
        session.verify_sel::<(&NSString,), Bool>(sel!(canSetSessionPreset:)).unwrap();
        session.verify_sel::<(&NSString,), ()>(sel!(setSessionPreset:)).unwrap();
        session.verify_sel::<(&AnyObject,), Bool>(sel!(canAddInput:)).unwrap();
        session.verify_sel::<(&AnyObject,), ()>(sel!(addInput:)).unwrap();
        session.verify_sel::<(&AnyObject,), Bool>(sel!(canAddOutput:)).unwrap();
        session.verify_sel::<(&AnyObject,), ()>(sel!(addOutput:)).unwrap();
        session.verify_sel::<(), ()>(sel!(startRunning)).unwrap();
        session.verify_sel::<(), ()>(sel!(stopRunning)).unwrap();
        session.verify_sel::<(), Bool>(sel!(isRunning)).unwrap();
        AVCaptureDeviceInput::class().verify_sel::<(&AVCaptureDevice, *mut *mut NSError), *mut AnyObject>(sel!(initWithDevice:error:)).unwrap();
        let output = AVCaptureVideoDataOutput::class();
        output.verify_sel::<(Option<&NSDictionary>,), ()>(sel!(setVideoSettings:)).unwrap();
        output.verify_sel::<(Bool,), ()>(sel!(setAlwaysDiscardsLateVideoFrames:)).unwrap();
        output.verify_sel::<(Option<&AnyObject>, Option<&DispatchQueue>), ()>(sel!(setSampleBufferDelegate:queue:)).unwrap();
    }

    /// A 420v picture in a sample buffer, as a camera delivers it.
    fn sample_buffer(width: usize, height: usize) -> CFRetained<CMSampleBuffer> {
        // SAFETY: creation functions given pointers to locals to return through; what they
        // return is owned here.
        unsafe {
            let mut pixels: *mut CVPixelBuffer = ptr::null_mut();
            assert_eq!(
                CVPixelBufferCreate(None, width, height, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange, None, NonNull::from(&mut pixels)),
                0
            );
            let pixels = CFRetained::from_raw(NonNull::new(pixels).unwrap());
            let mut format: *const CMVideoFormatDescription = ptr::null();
            assert_eq!(CMVideoFormatDescriptionCreateForImageBuffer(None, &pixels, NonNull::from(&mut format)), 0);
            let format = CFRetained::from_raw(NonNull::new(format.cast_mut()).unwrap());
            let mut timing = CMSampleTimingInfo { duration: kCMTimeInvalid, presentationTimeStamp: kCMTimeZero, decodeTimeStamp: kCMTimeInvalid };
            let mut sample: *mut CMSampleBuffer = ptr::null_mut();
            assert_eq!(
                CMSampleBuffer::create_ready_with_image_buffer(None, &pixels, &format, NonNull::from(&mut timing), NonNull::from(&mut sample)),
                0
            );
            CFRetained::from_raw(NonNull::new(sample).unwrap())
        }
    }

    #[test]
    fn the_delegate_hands_over_the_frame() {
        let frames: Arc<Mutex<Vec<(PixelBuffer, u64)>>> = Arc::default();
        let sink = frames.clone();
        let delegate = FrameDelegate::new(Arc::new(move |buffer, micros| lock(&sink).push((buffer, micros))));
        assert!(delegate.respondsToSelector(sel!(captureOutput:didOutputSampleBuffer:fromConnection:)));
        assert!(delegate.conformsToProtocol(<dyn AVCaptureVideoDataOutputSampleBufferDelegate>::protocol().expect("the delegate protocol")));

        let sample = sample_buffer(64, 48);
        let nothing: Option<&AnyObject> = None;
        let before = Clock::now_micros();
        // SAFETY: the delegate method, sent what AVFoundation sends it: a sample buffer, and
        // two objects it does nothing with.
        let _: () = unsafe { msg_send![&*delegate, captureOutput: nothing, didOutputSampleBuffer: &*sample, fromConnection: nothing] };
        let after = Clock::now_micros();

        let frames = lock(&frames);
        assert_eq!(frames.len(), 1);
        let (buffer, micros) = &frames[0];
        assert_eq!((buffer.width(), buffer.height(), buffer.pixel_format()), (64, 48, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange));
        assert!((before..=after).contains(micros), "captured at {micros}, between {before} and {after}");
    }

    #[test]
    fn the_video_settings_ask_for_420v() {
        let settings = video_settings();
        assert_eq!(settings.count(), 1);
        let format = settings.objectForKey(&NSString::from_str("PixelFormatType")).expect("a pixel format");
        let format = format.downcast::<NSNumber>().expect("a number");
        assert_eq!(format.unsignedIntValue(), u32::from_be_bytes(*b"420v"));
    }
}
