//! The VideoToolbox encoder and decoder, and the header every encoded frame travels with.
//! (Port of `Packages/RemoteMacKit/Sources/RemoteMacKit/Video/VideoCodec.swift`.)

use std::ffi::{c_char, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr::{self, NonNull};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, ThreadId};

use block2::RcBlock;
use dispatch2::{DispatchQoS, DispatchQueue, GlobalQueueIdentifier};
use objc2_core_foundation::{CFArray, CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType, Type};
use objc2_core_media::{
    CMBlockBuffer, CMFormatDescription, CMSampleBuffer, CMSampleTimingInfo, CMTime, CMTimeFlags,
    CMVideoFormatDescriptionCreateFromH264ParameterSets, CMVideoFormatDescriptionCreateFromHEVCParameterSets,
    CMVideoFormatDescriptionGetDimensions, CMVideoFormatDescriptionGetH264ParameterSetAtIndex,
    CMVideoFormatDescriptionGetHEVCParameterSetAtIndex, kCMBlockBufferNoErr, kCMSampleAttachmentKey_NotSync,
    kCMTimeInvalid, kCMVideoCodecType_H264, kCMVideoCodecType_HEVC,
};
use objc2_core_video::{
    CVImageBuffer, kCVImageBufferColorPrimaries_ITU_R_709_2, kCVImageBufferTransferFunction_ITU_R_709_2,
    kCVImageBufferYCbCrMatrix_ITU_R_709_2, kCVPixelBufferIOSurfacePropertiesKey,
    kCVPixelBufferMetalCompatibilityKey, kCVPixelBufferPixelFormatTypeKey,
};
use objc2_video_toolbox::{
    VTCompressionSession, VTDecodeFrameFlags, VTDecodeInfoFlags, VTDecompressionSession, VTEncodeInfoFlags,
    VTSessionSetProperty, kVTCompressionPropertyKey_AllowFrameReordering, kVTCompressionPropertyKey_AllowOpenGOP,
    kVTCompressionPropertyKey_AverageBitRate, kVTCompressionPropertyKey_ColorPrimaries,
    kVTCompressionPropertyKey_DataRateLimits, kVTCompressionPropertyKey_ExpectedFrameRate,
    kVTCompressionPropertyKey_H264EntropyMode, kVTCompressionPropertyKey_MaxFrameDelayCount,
    kVTCompressionPropertyKey_MaxKeyFrameInterval, kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration,
    kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality, kVTCompressionPropertyKey_ProfileLevel,
    kVTCompressionPropertyKey_RealTime, kVTCompressionPropertyKey_TransferFunction,
    kVTCompressionPropertyKey_YCbCrMatrix, kVTDecompressionPropertyKey_RealTime,
    kVTEncodeFrameOptionKey_ForceKeyFrame, kVTH264EntropyMode_CABAC, kVTProfileLevel_H264_High_AutoLevel,
    kVTProfileLevel_HEVC_Main_AutoLevel, kVTPropertyNotSupportedErr,
    kVTVideoDecoderSpecification_EnableHardwareAcceleratedVideoDecoder,
    kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder,
};
use remotemac_core::{ByteReader, ByteWriter, Clock, VideoCodec};

use crate::PixelBuffer;

/// `noErr`.
const NO_ERR: i32 = 0;

/// One of a framework's constants. They are `extern` statics, which Rust will not read
/// outside `unsafe`.
macro_rules! constant {
    ($name:ident) => {{
        // SAFETY: an immutable constant that the framework exports and sets up before any
        // code of ours runs.
        unsafe { $name }
    }};
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncoderSettings {
    pub width: usize,
    pub height: usize,
    pub fps: usize,
    /// Bits per second.
    pub bitrate: i64,
    pub codec: VideoCodec,
    /// Ask for 4:4:4 chroma (HEVC only). Whether the encoder gives it: [`VideoEncoder::chroma444`].
    pub chroma444: bool,
}

impl EncoderSettings {
    /// HEVC, 4:2:0.
    pub fn new(width: usize, height: usize, fps: usize, bitrate: i64) -> Self {
        Self { width, height, fps, bitrate, codec: VideoCodec::Hevc, chroma444: false }
    }
}

/// One frame as it goes on the wire: the header (see [`VideoFrameInfo`]) and the encoded picture.
#[derive(Debug, Clone)]
pub struct EncodedFrame {
    pub payload: Vec<u8>,
    pub keyframe: bool,
    /// A re-encode of the picture the viewer already has.
    pub still: bool,
    pub capture_time_micros: u64,
    /// How long it spent in the encoder.
    pub encode_millis: f64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodecError(pub String);

impl std::fmt::Display for CodecError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for CodecError {}

const FLAG_KEYFRAME: u8 = 1;
const FLAG_HEVC: u8 = 2;
const FLAG_444: u8 = 4;
/// The same picture as the frame before, encoded again to sharpen it: not part of any motion.
const FLAG_STILL: u8 = 8;

/// The header at the front of every encoded frame's payload:
/// `[flags u8: 1 keyframe, 2 HEVC, 4 4:4:4, 8 still][capture time µs u64][width u16][height u16]`,
/// then on keyframes `[parameter set count u8]{[length u16][bytes]}`, then the picture's NAL units
/// (each with a 4-byte length). Keyframes carry the parameter sets in-band so that a receiver can
/// build, or rebuild, its decoder from any keyframe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoFrameInfo {
    pub keyframe: bool,
    pub hevc: bool,
    pub chroma444: bool,
    pub still: bool,
    pub capture_time_micros: u64,
    pub width: usize,
    pub height: usize,
}

impl VideoFrameInfo {
    pub const HEADER_SIZE: usize = 13;

    /// What a payload's header says, if it has one.
    pub fn parse(payload: &[u8]) -> Option<VideoFrameInfo> {
        let mut r = ByteReader::new(payload);
        let flags = r.u8().ok()?;
        let capture_time_micros = r.u64().ok()?;
        let width = r.u16().ok()?;
        let height = r.u16().ok()?;
        Some(VideoFrameInfo {
            keyframe: flags & FLAG_KEYFRAME != 0,
            hevc: flags & FLAG_HEVC != 0,
            chroma444: flags & FLAG_444 != 0,
            still: flags & FLAG_STILL != 0,
            capture_time_micros,
            width: width as usize,
            height: height as usize,
        })
    }

    /// Capture timestamp (the sender's clock, microseconds) of an encoded frame's payload, without
    /// decoding it. It needs only the flags and the time to be there, not the whole header.
    pub fn capture_time_micros(payload: &[u8]) -> Option<u64> {
        if payload.len() < 9 {
            return None;
        }
        let mut r = ByteReader::new(payload);
        let _ = r.u8();
        r.u64().ok()
    }

    /// Whether a payload is a re-encode of a still picture. False for anything too short to say.
    pub fn is_still(payload: &[u8]) -> bool {
        payload.first().is_some_and(|flags| flags & FLAG_STILL != 0)
    }
}

/// A VideoToolbox or CoreMedia object kept where several threads can reach it.
struct Shared<T>(CFRetained<T>);

// SAFETY: these three are reference counted atomically, as every CF object is. A format
// description never changes once made. The two kinds of session do their own locking: frames
// may be given to one, its properties set and the session invalidated from different threads
// (the Swift original does just that).
unsafe impl Send for Shared<VTCompressionSession> {}
unsafe impl Sync for Shared<VTCompressionSession> {}
unsafe impl Send for Shared<VTDecompressionSession> {}
unsafe impl Sync for Shared<VTDecompressionSession> {}
unsafe impl Send for Shared<CMFormatDescription> {}
unsafe impl Sync for Shared<CMFormatDescription> {}

impl<T: Type> Clone for Shared<T> {
    /// Another reference to the same object.
    fn clone(&self) -> Self {
        Shared(self.0.clone())
    }
}

impl<T> std::ops::Deref for Shared<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0
    }
}

/// A lock that a panic somewhere else cannot leave unusable: what it guards is plain data that
/// is never left half-changed.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Run what a VideoToolbox callback does. A panic (from the code the frame is handed to) must
/// not travel back into VideoToolbox.
fn contained(what: &str, work: impl FnOnce()) {
    if catch_unwind(AssertUnwindSafe(work)).is_err() {
        remotemac_core::error!("{what}: the callback panicked");
    }
}

/// Do `work` on some other thread, soon.
fn elsewhere(work: impl FnOnce() + Send + 'static) {
    DispatchQueue::global_queue(GlobalQueueIdentifier::QualityOfService(DispatchQoS::Default)).exec_async(work);
}

/// Take one mention of this thread out of a list of the threads that are in a callback.
fn leave(in_callback: &mut Vec<ThreadId>) {
    let this = thread::current().id();
    if let Some(index) = in_callback.iter().position(|thread| *thread == this) {
        in_callback.swap_remove(index);
    }
}

fn dictionary(keys: &[&CFString], values: &[&CFType]) -> CFRetained<CFDictionary<CFString, CFType>> {
    CFDictionary::from_slices(keys, values)
}

/// `VTSessionSetProperty`, for either kind of session.
fn set_property(session: &CFType, key: &CFString, value: &CFType) -> i32 {
    // SAFETY: `session` is a live VideoToolbox session, the key and the value live CF objects.
    // A value of the wrong kind for a key is refused with an error.
    unsafe { VTSessionSetProperty(session, key, Some(value)) }
}

/// Microseconds as a `CMTime` (what `CMTimeMake(micros, 1_000_000)` returns).
fn time_from_micros(micros: u64) -> CMTime {
    CMTime {
        value: i64::try_from(micros).unwrap_or(i64::MAX),
        timescale: 1_000_000,
        flags: CMTimeFlags::Valid,
        epoch: 0,
    }
}

/// `kVTCompressionPropertyKey_MaximumRealTimeFrameRate`, where the system has it (macOS 15 on).
/// Looked up by name, so that a program with this in it still loads on a system without it.
fn maximum_real_time_frame_rate_key() -> Option<&'static CFString> {
    // SAFETY: a valid handle and a NUL-terminated name; `dlsym` returns null for a name that
    // no loaded library exports.
    let symbol = unsafe {
        libc::dlsym(libc::RTLD_DEFAULT, c"kVTCompressionPropertyKey_MaximumRealTimeFrameRate".as_ptr())
    };
    let symbol = symbol.cast::<*const CFString>();
    if symbol.is_null() {
        return None;
    }
    // SAFETY: the symbol is VideoToolbox's `const CFStringRef` of that name: a pointer-sized
    // variable that holds a CFString which lives as long as the process.
    unsafe { (*symbol).as_ref() }
}

/// Hardware video encoder tuned for interactive streaming: no B-frames, no look-ahead,
/// keyframes only on request, one frame in → one frame out. It is for one picture size.
/// Frames go in from one thread at a time; what comes out is handed to `on_encoded` on a thread
/// of VideoToolbox's, in encode order.
pub struct VideoEncoder {
    inner: Arc<EncoderInner>,
}

struct EncoderInner {
    codec: VideoCodec,
    /// What the encoder actually produces (may differ from the request after fallback).
    chroma444: bool,
    state: Mutex<EncoderState>,
    /// Signalled when a callback returns and when a session has been invalidated: what
    /// `invalidate` may be waiting for.
    idle: Condvar,
    /// Held while the bit rate is changed: so that the rate in the settings and the rate the
    /// session was last given are the same one.
    rate: Mutex<()>,
    on_encoded: Box<dyn Fn(EncodedFrame) + Send + Sync>,
    on_dropped: Box<dyn Fn() + Send + Sync>,
}

struct EncoderState {
    settings: EncoderSettings,
    session: Option<Shared<VTCompressionSession>>,
    pending_keyframe: bool,
    invalidated: bool,
    last_pts_micros: u64,
    /// The threads that are in `on_encoded` or `on_dropped` right now.
    in_callback: Vec<ThreadId>,
    /// The session is being invalidated, which hands over the frames that were still in it.
    finishing: bool,
    /// Whatever else comes out of the session is to go nowhere.
    silenced: bool,
}

impl VideoEncoder {
    /// `on_dropped`: a frame that went in will not come out (the encoder dropped it, or failed).
    /// It is called on a thread of VideoToolbox's, as `on_encoded` is. Every frame that `encode`
    /// takes ends in exactly one of the two (but see [`VideoEncoder::invalidate`] for one that is
    /// called from inside them, and nothing is called once the encoder has been dropped).
    pub fn new(
        settings: EncoderSettings,
        on_encoded: impl Fn(EncodedFrame) + Send + Sync + 'static,
        on_dropped: impl Fn() + Send + Sync + 'static,
    ) -> Result<Self, CodecError> {
        let mut want444 = settings.chroma444 && settings.codec == VideoCodec::Hevc;
        let mut created = create_compression_session(&settings, want444);
        if created.is_err() && want444 {
            want444 = false;
            created = create_compression_session(&settings, false);
        }
        let session =
            created.map_err(|status| CodecError(format!("could not create the encoder session (status {status})")))?;
        Ok(Self {
            inner: Arc::new(EncoderInner {
                codec: settings.codec,
                chroma444: want444,
                state: Mutex::new(EncoderState {
                    settings,
                    session: Some(session),
                    pending_keyframe: true,
                    invalidated: false,
                    last_pts_micros: 0,
                    in_callback: Vec::new(),
                    finishing: false,
                    silenced: false,
                }),
                idle: Condvar::new(),
                rate: Mutex::new(()),
                on_encoded: Box::new(on_encoded),
                on_dropped: Box::new(on_dropped),
            }),
        })
    }

    pub fn settings(&self) -> EncoderSettings {
        lock(&self.inner.state).settings
    }

    /// Whether the stream really is 4:4:4 (the hardware may not offer it).
    pub fn chroma444(&self) -> bool {
        self.inner.chroma444
    }

    /// Encode one frame. False if it was not taken (nothing will come out for it).
    ///
    /// `still` marks a picture that has been submitted before and is only being encoded again so
    /// that it sharpens up; the receiver shows such frames at once and keeps them out of its
    /// motion timing.
    ///
    /// VideoToolbox may keep this call waiting until a callback has returned (it does for a
    /// session's first frame): do not call it while holding a lock that the callbacks take.
    pub fn encode(&self, buffer: &PixelBuffer, capture_time_micros: u64, still: bool) -> bool {
        let (session, key, pts_micros) = {
            let mut state = lock(&self.inner.state);
            let key = state.pending_keyframe;
            state.pending_keyframe = false;
            // Rate control reads frame durations off the timestamps, so they must only ever go
            // forwards (a re-encode stamped "now" can be followed by a captured frame stamped a
            // moment earlier).
            state.last_pts_micros = capture_time_micros.max(state.last_pts_micros.saturating_add(1));
            let session = if state.invalidated { None } else { state.session.clone() };
            (session, key, state.last_pts_micros)
        };
        let Some(session) = session else { return false };
        let properties = key.then(|| {
            dictionary(&[constant!(kVTEncodeFrameOptionKey_ForceKeyFrame)], &[CFBoolean::new(true)])
        });
        let pts = time_from_micros(pts_micros);
        let no_duration = constant!(kCMTimeInvalid);
        let t0 = Clock::now_nanos();
        // Weak: a frame that comes out once the encoder is gone goes nowhere.
        let weak = Arc::downgrade(&self.inner);
        let handler = RcBlock::new(move |status: i32, flags: VTEncodeInfoFlags, sample: *mut CMSampleBuffer| {
            contained("encoder", || {
                let Some(inner) = weak.upgrade() else { return };
                // SAFETY: VideoToolbox passes a sample buffer that is valid for the length of
                // this call, or null.
                let sample = unsafe { sample.as_ref() };
                inner.finished(status, flags, sample, key, still, capture_time_micros, t0);
            });
        });
        // SAFETY: the session and the pixel buffer are live objects; the properties are a
        // dictionary of a CFString key to a CFBoolean; no flags are asked for (null); and the
        // handler is a block of the signature VideoToolbox calls, which it copies to keep.
        let status = unsafe {
            session.encode_frame_with_output_handler(
                buffer.as_cv(),
                pts,
                no_duration,
                properties.as_deref().map(|p| p.as_opaque()),
                ptr::null_mut(),
                RcBlock::as_ptr(&handler),
            )
        };
        if status != NO_ERR && key {
            self.request_keyframe();
        }
        status == NO_ERR
    }

    pub fn set_bitrate(&self, bitrate: i64) {
        let _one_at_a_time = lock(&self.inner.rate);
        let session = {
            let mut state = lock(&self.inner.state);
            if state.invalidated || bitrate == state.settings.bitrate {
                return;
            }
            let Some(session) = state.session.clone() else { return };
            state.settings.bitrate = bitrate;
            session
        };
        // Not under the state's lock, which the output handler takes: nothing of VideoToolbox's
        // is called with it held.
        apply_bitrate(bitrate, &session);
    }

    /// The next frame encoded is a keyframe.
    pub fn request_keyframe(&self) {
        self.inner.request_keyframe();
    }

    /// Finish with the encoder: from any thread, any number of times. The frames that are still
    /// in it come out first, through the callbacks; this waits for them, and for a callback that
    /// is running, and none come after it.
    ///
    /// So never call it while holding a lock that `on_encoded` or `on_dropped` take: each would
    /// wait for the other. Called from inside one of those callbacks it does not wait (it would
    /// be waiting for itself): that callback is then the last, and the frames still in the
    /// encoder are not heard of again.
    pub fn invalidate(&self) {
        self.inner.invalidate();
    }
}

impl Drop for VideoEncoder {
    fn drop(&mut self) {
        self.invalidate();
    }
}

impl EncoderInner {
    fn request_keyframe(&self) {
        lock(&self.state).pending_keyframe = true;
    }

    fn invalidate(&self) {
        let mut state = lock(&self.state);
        state.invalidated = true;
        let session = state.session.take();
        if state.in_callback.contains(&thread::current().id()) {
            // Invalidating a session waits for its output handler to return, and this is the
            // output handler: it would wait for ever. Another thread does it, and gets on with
            // it once this callback has returned.
            state.silenced = true;
            drop(state);
            if let Some(session) = session {
                // SAFETY: a live session.
                elsewhere(move || unsafe { session.invalidate() });
            }
            return;
        }
        if let Some(session) = session {
            state.finishing = true;
            drop(state);
            // SAFETY: a live session. Not under the lock: the frames that are still in the
            // encoder come out through the output handler now, which takes the lock, and this
            // returns when the last of them has been handed over.
            unsafe { session.invalidate() };
            state = lock(&self.state);
            state.finishing = false;
            self.idle.notify_all();
        }
        // The session may have been taken by another call, which is not done with it yet.
        while state.finishing || !state.in_callback.is_empty() {
            state = self.idle.wait(state).unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// What the output handler does with one frame. On a thread of VideoToolbox's.
    #[allow(clippy::too_many_arguments)]
    fn finished(
        &self,
        status: i32,
        flags: VTEncodeInfoFlags,
        sample: Option<&CMSampleBuffer>,
        key: bool,
        still: bool,
        capture_time_micros: u64,
        t0: u64,
    ) {
        {
            let mut state = lock(&self.state);
            if state.silenced {
                return;
            }
            state.in_callback.push(thread::current().id());
        }
        let _in_callback = EncoderCallback(self);
        let sample = match sample {
            Some(sample) if status == NO_ERR && !flags.contains(VTEncodeInfoFlags::FrameDropped) => sample,
            _ => {
                // The frame the keyframe request rode on never came out; ask again.
                if key {
                    self.request_keyframe();
                }
                (self.on_dropped)();
                return;
            }
        };
        let Some((payload, keyframe)) = make_payload(sample, self.codec, self.chroma444, still, capture_time_micros)
        else {
            // Encoded but unusable: the receiver's picture no longer matches the encoder's, so
            // start over.
            self.request_keyframe();
            (self.on_dropped)();
            return;
        };
        let encode_millis = Clock::now_nanos().saturating_sub(t0) as f64 / 1e6;
        (self.on_encoded)(EncodedFrame { payload, keyframe, still, capture_time_micros, encode_millis });
    }
}

/// For as long as it lives, this thread is in one of the encoder's callbacks.
struct EncoderCallback<'a>(&'a EncoderInner);

impl Drop for EncoderCallback<'_> {
    fn drop(&mut self) {
        let mut state = lock(&self.0.state);
        leave(&mut state.in_callback);
        if state.in_callback.is_empty() {
            self.0.idle.notify_all();
        }
    }
}

/// A session with everything set on it, ready for frames. The error is an `OSStatus`.
fn create_compression_session(
    settings: &EncoderSettings,
    chroma444: bool,
) -> Result<Shared<VTCompressionSession>, i32> {
    let hevc = settings.codec == VideoCodec::Hevc;
    let codec_type = if hevc { kCMVideoCodecType_HEVC } else { kCMVideoCodecType_H264 };
    // Prefer the hardware encoder but don't fail on machines without one.
    let specification = dictionary(
        &[constant!(kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder)],
        &[CFBoolean::new(true)],
    );
    let mut out: *mut VTCompressionSession = ptr::null_mut();
    // SAFETY: the specification is a dictionary of a CFString key to a CFBoolean; no output
    // callback is given, which is what encoding with an output handler per frame calls for;
    // `out` is a valid place for the session.
    let status = unsafe {
        VTCompressionSession::create(
            None,
            i32::try_from(settings.width).unwrap_or(i32::MAX),
            i32::try_from(settings.height).unwrap_or(i32::MAX),
            codec_type,
            Some(specification.as_opaque()),
            None,
            None,
            None,
            ptr::null_mut(),
            NonNull::from(&mut out),
        )
    };
    // SAFETY: a session that was put in `out` is ours to release (the create rule).
    let session = NonNull::new(out).map(|session| unsafe { CFRetained::from_raw(session) });
    let session = match session {
        Some(session) if status == NO_ERR => session,
        _ => return Err(if status == NO_ERR { -1 } else { status }),
    };
    let set = |key: &CFString, value: &CFType| set_property(&session, key, value);
    let yes = CFBoolean::new(true);
    let no = CFBoolean::new(false);

    if chroma444 {
        // Not in the public headers but listed by the encoder's supported-property dictionary.
        let level = CFString::from_static_str("HEVC_Main444_AutoLevel");
        if set(constant!(kVTCompressionPropertyKey_ProfileLevel), &level) != NO_ERR {
            // SAFETY: a live session, which nothing else has seen yet.
            unsafe { session.invalidate() };
            return Err(kVTPropertyNotSupportedErr);
        }
    } else if hevc {
        set(constant!(kVTCompressionPropertyKey_ProfileLevel), constant!(kVTProfileLevel_HEVC_Main_AutoLevel));
    } else {
        set(constant!(kVTCompressionPropertyKey_ProfileLevel), constant!(kVTProfileLevel_H264_High_AutoLevel));
        set(constant!(kVTCompressionPropertyKey_H264EntropyMode), constant!(kVTH264EntropyMode_CABAC));
    }
    // "Real time" sounds right for a live stream, but on Apple silicon it is the wrong thing to
    // say. With it, once a session is three seconds' worth of frames old (3 × ExpectedFrameRate),
    // the hardware encoder stops finishing frames as fast as it can and spreads each one over a
    // frame interval or more — for the rest of the session. Measured on an M4 Pro at 3104×2006:
    // 8 ms per frame becomes 17 ms at 60 fps and 22 ms at 120 fps. Without it every frame is
    // encoded flat out, and rate control (frame sizes, adherence to the target) is unchanged.
    // Speed is asked for explicitly below.
    set(constant!(kVTCompressionPropertyKey_RealTime), if cfg!(target_arch = "aarch64") { no } else { yes });
    set(constant!(kVTCompressionPropertyKey_AllowFrameReordering), no);
    set(constant!(kVTCompressionPropertyKey_MaxFrameDelayCount), &CFNumber::new_i64(0));
    set(constant!(kVTCompressionPropertyKey_AllowOpenGOP), no);
    // Keyframes are large and add latency; only send them when the receiver asks.
    set(constant!(kVTCompressionPropertyKey_MaxKeyFrameInterval), &CFNumber::new_i64(1_000_000));
    set(constant!(kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration), &CFNumber::new_i64(0));
    // Where the real-time hint is still given (above), a high expected rate puts off the
    // slow-down it brings, and a high real-time ceiling favours per-frame speed. Rate control
    // follows the real timestamps, not these hints.
    let rate = CFNumber::new_i64(i64::try_from(settings.fps.max(120)).unwrap_or(i64::MAX));
    set(constant!(kVTCompressionPropertyKey_ExpectedFrameRate), &rate);
    if let Some(key) = maximum_real_time_frame_rate_key() {
        set(key, &rate);
    }
    // The single biggest lever on encode time (8 ms instead of 14 ms at 3104×2006).
    set(constant!(kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality), yes);
    set(constant!(kVTCompressionPropertyKey_ColorPrimaries), constant!(kCVImageBufferColorPrimaries_ITU_R_709_2));
    set(
        constant!(kVTCompressionPropertyKey_TransferFunction),
        constant!(kCVImageBufferTransferFunction_ITU_R_709_2),
    );
    set(constant!(kVTCompressionPropertyKey_YCbCrMatrix), constant!(kCVImageBufferYCbCrMatrix_ITU_R_709_2));
    apply_bitrate(settings.bitrate, &session);
    // SAFETY: a live session.
    unsafe { session.prepare_to_encode_frames() };
    Ok(Shared(session))
}

fn apply_bitrate(bitrate: i64, session: &VTCompressionSession) {
    set_property(session, constant!(kVTCompressionPropertyKey_AverageBitRate), &CFNumber::new_i64(bitrate));
    // Hard ceiling over a short window so a burst of screen change can't flood the link:
    // twice the rate's bytes in any one second.
    let limits = CFArray::from_retained_objects(&[
        CFNumber::new_i64(bitrate.saturating_mul(2) / 8),
        CFNumber::new_i64(1),
    ]);
    set_property(session, constant!(kVTCompressionPropertyKey_DataRateLimits), &limits);
}

/// The payload for one encoded frame, and whether it is a keyframe. `None`: it cannot be sent.
fn make_payload(
    sample: &CMSampleBuffer,
    codec: VideoCodec,
    chroma444: bool,
    still: bool,
    capture_time_micros: u64,
) -> Option<(Vec<u8>, bool)> {
    // SAFETY: `sample` is a live sample buffer.
    let block = unsafe { sample.data_buffer() }?;
    // SAFETY: as above.
    let format = unsafe { sample.format_description() }?;
    let keyframe = !is_not_sync(sample);
    // SAFETY: `block` is a live block buffer.
    let length = unsafe { block.data_length() };
    // SAFETY: `format` is a live format description (of video: it came from the encoder).
    let dimensions = unsafe { CMVideoFormatDescriptionGetDimensions(&format) };

    let mut w = ByteWriter::with_capacity(length + 256);
    let mut flags = 0u8;
    if keyframe {
        flags |= FLAG_KEYFRAME;
    }
    if codec == VideoCodec::Hevc {
        flags |= FLAG_HEVC;
    }
    if chroma444 {
        flags |= FLAG_444;
    }
    if still {
        flags |= FLAG_STILL;
    }
    w.u8(flags);
    w.u64(capture_time_micros);
    w.u16(dimensions.width.clamp(0, i32::from(u16::MAX)) as u16);
    w.u16(dimensions.height.clamp(0, i32::from(u16::MAX)) as u16);
    if keyframe {
        let sets = parameter_sets(&format, codec);
        if sets.is_empty() {
            return None;
        }
        // The format has no room for more sets, or longer ones, than these say.
        w.u8(u8::try_from(sets.len()).ok()?);
        for set in sets {
            w.u16(u16::try_from(set.len()).ok()?);
            w.raw(set);
        }
    }
    let mut out = w.into_inner();
    // The encoder hands over one contiguous block: append it in a single copy.
    let mut contiguous = 0usize;
    let mut pointer: *mut c_char = ptr::null_mut();
    // SAFETY: `block` is live; the three places written to are valid, the one not wanted null.
    let status = unsafe { block.data_pointer(0, &mut contiguous, ptr::null_mut(), &mut pointer) };
    if status == kCMBlockBufferNoErr && contiguous >= length && !pointer.is_null() {
        // SAFETY: the block buffer says `contiguous` bytes (at least `length`) can be read at
        // `pointer`, and it is retained for as long as the slice is used.
        out.extend_from_slice(unsafe { std::slice::from_raw_parts(pointer.cast::<u8>(), length) });
        return Some((out, keyframe));
    }
    let header_length = out.len();
    out.resize(header_length + length, 0);
    let destination = NonNull::from(&mut out[header_length..]).cast::<c_void>();
    // SAFETY: the destination has room for the `length` bytes asked for.
    let status = unsafe { block.copy_data_bytes(0, length, destination) };
    if status != kCMBlockBufferNoErr {
        return None;
    }
    Some((out, keyframe))
}

/// Whether the sample is marked as depending on others (so: not a keyframe).
fn is_not_sync(sample: &CMSampleBuffer) -> bool {
    // SAFETY: `sample` is a live sample buffer.
    let Some(attachments) = (unsafe { sample.sample_attachments_array(false) }) else { return false };
    if attachments.count() < 1 {
        return false;
    }
    // SAFETY: the index is within the array, whose values are CF objects (dictionaries, one
    // per sample) that it keeps alive.
    let first = unsafe { attachments.value_at_index(0).cast::<CFType>().as_ref() };
    let Some(first) = first.and_then(|first| first.downcast_ref::<CFDictionary>()) else { return false };
    let key: *const CFString = constant!(kCMSampleAttachmentKey_NotSync);
    // SAFETY: the key is a live CFString, as this dictionary's keys are; a value in it is a CF
    // object that the dictionary keeps alive.
    let value = unsafe { first.value(key.cast()).cast::<CFType>().as_ref() };
    let Some(value) = value else { return false };
    if let Some(flag) = value.downcast_ref::<CFBoolean>() {
        return flag.value();
    }
    // A number that is exactly 0 or 1 says the same thing.
    value.downcast_ref::<CFNumber>().and_then(|number| number.as_i64()) == Some(1)
}

/// The parameter sets (VPS/SPS/PPS, or SPS/PPS) in a format description, in its order. Empty if
/// they cannot be had.
fn parameter_sets(format: &CMFormatDescription, codec: VideoCodec) -> Vec<&[u8]> {
    let mut sets = Vec::new();
    let mut count = 0usize;
    let mut index = 0usize;
    loop {
        let mut pointer: *const u8 = ptr::null();
        let mut size = 0usize;
        // SAFETY: `format` is a live format description; the three places written to are valid,
        // the one not wanted null.
        let status = unsafe {
            if codec == VideoCodec::Hevc {
                CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(
                    format,
                    index,
                    &mut pointer,
                    &mut size,
                    &mut count,
                    ptr::null_mut(),
                )
            } else {
                CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                    format,
                    index,
                    &mut pointer,
                    &mut size,
                    &mut count,
                    ptr::null_mut(),
                )
            }
        };
        if status != NO_ERR || pointer.is_null() {
            return Vec::new();
        }
        // SAFETY: the pointer is to `size` bytes inside the format description, which stay
        // where they are for as long as it lives: the slice borrows from it.
        sets.push(unsafe { std::slice::from_raw_parts(pointer, size) });
        index += 1;
        if index >= count {
            break;
        }
    }
    sets
}

/// One decoded frame.
#[derive(Debug, Clone)]
pub struct DecodedFrame {
    pub pixel_buffer: PixelBuffer,
    pub capture_time_micros: u64,
    /// The sender marked this as a re-encode of the picture before it (show at once; it is not
    /// motion).
    pub still: bool,
    pub keyframe: bool,
    /// How long it spent in the decoder.
    pub decode_millis: f64,
}

/// A hardware decoder for a stream of payloads as [`VideoEncoder`] makes them. It follows the
/// stream's size and codec by itself (a keyframe carries all it needs).
pub struct VideoDecoder {
    inner: Arc<DecoderInner>,
}

struct DecoderInner {
    output_pixel_format: Option<u32>,
    state: Mutex<DecoderState>,
    on_decoded: Box<dyn Fn(DecodedFrame) + Send + Sync>,
    on_failure: Box<dyn Fn() + Send + Sync>,
}

struct DecoderState {
    session: Option<Shared<VTDecompressionSession>>,
    format: Option<Shared<CMFormatDescription>>,
    /// The threads that VideoToolbox is calling `on_decoded` or `on_failure` on right now.
    in_callback: Vec<ThreadId>,
}

impl VideoDecoder {
    /// `output_pixel_format`: the `kCVPixelFormatType_…` to decode to (`None`: whatever the
    /// decoder likes best, for display). `on_decoded` is called on a thread of VideoToolbox's,
    /// in decode order. `on_failure`: a payload could not be decoded — the stream can't be
    /// decoded from here, and needs a keyframe. It is called from `decode` itself or on a thread
    /// of VideoToolbox's.
    pub fn new(
        output_pixel_format: Option<u32>,
        on_decoded: impl Fn(DecodedFrame) + Send + Sync + 'static,
        on_failure: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        Self {
            inner: Arc::new(DecoderInner {
                output_pixel_format,
                state: Mutex::new(DecoderState { session: None, format: None, in_callback: Vec::new() }),
                on_decoded: Box::new(on_decoded),
                on_failure: Box::new(on_failure),
            }),
        }
    }

    /// Decode one frame's payload. Frames come out through `on_decoded`, in order.
    /// Call it from one thread at a time, in frame order.
    ///
    /// VideoToolbox may keep this call waiting until a callback has returned (it does when
    /// frames go in faster than the callbacks take them): do not call it while holding a lock
    /// that the callbacks take.
    pub fn decode(&self, payload: &[u8]) {
        let inner = &self.inner;
        let failure = || (inner.on_failure)();
        let mut r = ByteReader::new(payload);
        // The size is in the header for whoever reads it without decoding; the decoder takes
        // the picture's from the parameter sets.
        let (Ok(flags), Ok(capture_time_micros), Ok(_width), Ok(_height)) = (r.u8(), r.u64(), r.u16(), r.u16())
        else {
            return failure();
        };
        let keyframe = flags & FLAG_KEYFRAME != 0;
        let still = flags & FLAG_STILL != 0;
        let codec = if flags & FLAG_HEVC != 0 { VideoCodec::Hevc } else { VideoCodec::H264 };
        if keyframe {
            let count = match r.u8() {
                Ok(count) if count > 0 => count,
                _ => return failure(),
            };
            let mut sets: Vec<&[u8]> = Vec::with_capacity(count as usize);
            for _ in 0..count {
                let Ok(length) = r.u16() else { return failure() };
                let Ok(set) = r.raw(length as usize) else { return failure() };
                sets.push(set);
            }
            let Some(format) = make_format(&sets, codec) else { return failure() };
            let (session, has_format) = {
                let state = lock(&inner.state);
                (state.session.clone(), state.format.is_some())
            };
            let accepted = match &session {
                // SAFETY: a live session and a live format description.
                Some(session) if has_format => unsafe { session.can_accept_format_description(&format) },
                _ => false,
            };
            if !accepted && !inner.create_session(&format) {
                return failure();
            }
            lock(&inner.state).format = Some(format);
        }
        let current = {
            let state = lock(&inner.state);
            state.session.clone().zip(state.format.clone())
        };
        // Neither, for a delta frame before any keyframe.
        let Some((session, format)) = current else { return failure() };
        if r.remaining() == 0 {
            return failure();
        }
        let Some(sample) = make_sample_buffer(payload, r.offset(), &format, capture_time_micros) else {
            return failure();
        };
        let t0 = Clock::now_nanos();
        // Weak: a frame that comes out once the decoder is gone goes nowhere.
        let weak = Arc::downgrade(inner);
        let handler = RcBlock::new(
            move |status: i32, _flags: VTDecodeInfoFlags, image: *mut CVImageBuffer, _time: CMTime, _duration: CMTime| {
                contained("decoder", || {
                    let Some(inner) = weak.upgrade() else { return };
                    lock(&inner.state).in_callback.push(thread::current().id());
                    let _in_callback = DecoderCallback(&inner);
                    // SAFETY: VideoToolbox passes an image buffer that is valid for the length
                    // of this call, or null.
                    match unsafe { image.as_ref() } {
                        Some(image) if status == NO_ERR => (inner.on_decoded)(DecodedFrame {
                            pixel_buffer: PixelBuffer::retain(image),
                            capture_time_micros,
                            still,
                            keyframe,
                            decode_millis: Clock::now_nanos().saturating_sub(t0) as f64 / 1e6,
                        }),
                        _ => (inner.on_failure)(),
                    }
                });
            },
        );
        // SAFETY: the session and the sample buffer are live objects; no flags are asked for
        // (null); and the handler is a block of the signature VideoToolbox calls, which it
        // copies to keep.
        let status = unsafe {
            session.decode_frame_with_output_handler(
                &sample,
                VTDecodeFrameFlags::Frame_EnableAsynchronousDecompression,
                ptr::null_mut(),
                RcBlock::as_ptr(&handler),
            )
        };
        if status != NO_ERR {
            // Typically kVTInvalidSessionErr after sleep/GPU reset: rebuild on the next keyframe.
            self.invalidate();
            failure();
        }
    }

    /// Let go of the decoder's session: from any thread, any number of times. The next keyframe
    /// builds a new one. The frames that are still in the decoder come out first, and this waits
    /// for them — so never call it while holding a lock that `on_decoded` or `on_failure` take.
    /// Called from inside one of those callbacks it does not wait (it would be waiting for
    /// itself): those frames come out once that callback has returned.
    pub fn invalidate(&self) {
        self.inner.invalidate();
    }
}

impl Drop for VideoDecoder {
    fn drop(&mut self) {
        self.invalidate();
    }
}

/// For as long as it lives, VideoToolbox is calling one of the decoder's callbacks on this thread.
struct DecoderCallback<'a>(&'a DecoderInner);

impl Drop for DecoderCallback<'_> {
    fn drop(&mut self) {
        leave(&mut lock(&self.0.state).in_callback);
    }
}

impl DecoderInner {
    fn invalidate(&self) {
        let mut state = lock(&self.state);
        state.format = None;
        self.discard_session(state);
    }

    /// Take the session out of the state, if there is one, and invalidate it.
    fn discard_session(&self, mut state: MutexGuard<'_, DecoderState>) {
        let session = state.session.take();
        let in_callback = state.in_callback.contains(&thread::current().id());
        // Not under the lock, which the output handler takes: invalidating waits for the
        // frames that are in the decoder to come out.
        drop(state);
        let Some(session) = session else { return };
        if in_callback {
            // And this is the output handler: it would wait for itself, for ever. Another
            // thread does it, and gets on with it once this callback has returned.
            // SAFETY: a live session.
            elsewhere(move || unsafe { session.invalidate() });
        } else {
            // SAFETY: a live session.
            unsafe { session.invalidate() };
        }
    }

    /// Replace the session with one for `format`. False (and no session) if there is none to be had.
    fn create_session(&self, format: &CMFormatDescription) -> bool {
        self.discard_session(lock(&self.state));
        let no_properties = dictionary(&[], &[]);
        let pixel_format = self.output_pixel_format.map(|format| CFNumber::new_i64(i64::from(format)));
        let mut keys: Vec<&CFString> =
            vec![constant!(kCVPixelBufferIOSurfacePropertiesKey), constant!(kCVPixelBufferMetalCompatibilityKey)];
        let mut values: Vec<&CFType> = vec![&no_properties, CFBoolean::new(true)];
        if let Some(pixel_format) = &pixel_format {
            keys.push(constant!(kCVPixelBufferPixelFormatTypeKey));
            values.push(pixel_format);
        }
        let attributes = dictionary(&keys, &values);
        let specification = dictionary(
            &[constant!(kVTVideoDecoderSpecification_EnableHardwareAcceleratedVideoDecoder)],
            &[CFBoolean::new(true)],
        );
        let mut out: *mut VTDecompressionSession = ptr::null_mut();
        // SAFETY: `format` is a live video format description; the two dictionaries have
        // CFString keys and values of the kinds their keys call for; no output callback is
        // given (null), which is what decoding with an output handler per frame calls for;
        // `out` is a valid place for the session.
        let status = unsafe {
            VTDecompressionSession::create(
                None,
                format,
                Some(specification.as_opaque()),
                Some(attributes.as_opaque()),
                ptr::null(),
                NonNull::from(&mut out),
            )
        };
        // SAFETY: a session that was put in `out` is ours to release (the create rule).
        let session = NonNull::new(out).map(|session| unsafe { CFRetained::from_raw(session) });
        let session = match session {
            Some(session) if status == NO_ERR => session,
            _ => {
                remotemac_core::error!("decoder session creation failed: {status}");
                return false;
            }
        };
        set_property(&session, constant!(kVTDecompressionPropertyKey_RealTime), CFBoolean::new(true));
        lock(&self.state).session = Some(Shared(session));
        true
    }
}

/// A format description made from a keyframe's parameter sets.
fn make_format(sets: &[&[u8]], codec: VideoCodec) -> Option<Shared<CMFormatDescription>> {
    // The CoreMedia calls want an array of base pointers that all stay valid for the call:
    // these point into the payload, which does.
    let pointers: Vec<NonNull<u8>> = sets.iter().map(|set| NonNull::from(*set).cast::<u8>()).collect();
    let sizes: Vec<usize> = sets.iter().map(|set| set.len()).collect();
    let pointers = NonNull::new(pointers.as_ptr().cast_mut())?;
    let sizes = NonNull::new(sizes.as_ptr().cast_mut())?;
    let mut out: *const CMFormatDescription = ptr::null();
    // SAFETY: `pointers` and `sizes` are arrays of `sets.len()` entries, each pointer to as
    // many readable bytes as its size says, and none of it is written to; `out` is a valid
    // place for the format description.
    let status = unsafe {
        if codec == VideoCodec::Hevc {
            CMVideoFormatDescriptionCreateFromHEVCParameterSets(
                None,
                sets.len(),
                pointers,
                sizes,
                4,
                None,
                NonNull::from(&mut out),
            )
        } else {
            CMVideoFormatDescriptionCreateFromH264ParameterSets(
                None,
                sets.len(),
                pointers,
                sizes,
                4,
                NonNull::from(&mut out),
            )
        }
    };
    // SAFETY: a format description that was put in `out` is ours to release (the create rule).
    let format = NonNull::new(out.cast_mut()).map(|format| unsafe { CFRetained::from_raw(format) })?;
    (status == NO_ERR).then_some(Shared(format))
}

/// Wraps the NAL data that follows the first `header` bytes of `payload`, copying it exactly once.
fn make_sample_buffer(
    payload: &[u8],
    header: usize,
    format: &CMFormatDescription,
    pts_micros: u64,
) -> Option<CFRetained<CMSampleBuffer>> {
    let data = payload.get(header..).filter(|data| !data.is_empty())?;
    let length = data.len();
    let mut block: *mut CMBlockBuffer = ptr::null_mut();
    // SAFETY: no memory is handed over (null): the block buffer is to allocate `length` bytes
    // of its own; `block` is a valid place for it.
    let status = unsafe {
        CMBlockBuffer::create_with_memory_block(
            None,
            ptr::null_mut(),
            length,
            None,
            ptr::null(),
            0,
            length,
            0,
            NonNull::from(&mut block),
        )
    };
    // SAFETY: a block buffer that was put in `block` is ours to release (the create rule).
    let block = NonNull::new(block).map(|block| unsafe { CFRetained::from_raw(block) })?;
    if status != kCMBlockBufferNoErr {
        return None;
    }
    // SAFETY: `data` is `length` readable bytes, and the block buffer is `length` long.
    let copied = unsafe { CMBlockBuffer::replace_data_bytes(NonNull::from(data).cast::<c_void>(), &block, 0, length) };
    if copied != kCMBlockBufferNoErr {
        return None;
    }
    let timing = CMSampleTimingInfo {
        duration: constant!(kCMTimeInvalid),
        presentationTimeStamp: time_from_micros(pts_micros),
        decodeTimeStamp: constant!(kCMTimeInvalid),
    };
    let size = length;
    let mut sample: *mut CMSampleBuffer = ptr::null_mut();
    // SAFETY: the block buffer and the format description are live; one timing entry and one
    // size entry are passed, as the counts say; `sample` is a valid place for the buffer.
    let status = unsafe {
        CMSampleBuffer::create_ready(None, Some(&block), Some(format), 1, 1, &timing, 1, &size, NonNull::from(&mut sample))
    };
    // SAFETY: a sample buffer that was put in `sample` is ours to release (the create rule).
    let sample = NonNull::new(sample).map(|sample| unsafe { CFRetained::from_raw(sample) })?;
    (status == NO_ERR).then_some(sample)
}

const _: () = {
    const fn crosses_threads<T: Send + Sync>() {}
    crosses_threads::<VideoEncoder>();
    crosses_threads::<VideoDecoder>();
};
