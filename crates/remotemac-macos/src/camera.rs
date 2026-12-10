//! The camera apps on the host see: feeding the viewer's camera into the system extension's
//! device, and installing that extension.
//! (Port of `App/Sources/Host/VirtualCamera.swift`.)

use std::ffi::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{AnyThread, DefinedClass, define_class, msg_send};
use objc2_core_foundation::{CFDictionary, CFNumber, CFRetained, CFString, CFType};
use objc2_core_media::{
    CMClock, CMFormatDescription, CMSampleBuffer, CMSampleTimingInfo, CMSimpleQueue, CMTime, CMVideoFormatDescriptionCreateForImageBuffer,
    CMVideoFormatDescriptionMatchesImageBuffer, kCMTimeInvalid,
};
use objc2_core_media_io::{
    CMIODeviceID, CMIODeviceStartStream, CMIODeviceStopStream, CMIOObjectGetPropertyData, CMIOObjectGetPropertyDataSize, CMIOObjectHasProperty,
    CMIOObjectID, CMIOObjectPropertyAddress, CMIOObjectPropertySelector, CMIOStreamCopyBufferQueue, CMIOStreamID, kCMIODevicePropertyDeviceIsRunning,
    kCMIODevicePropertyDeviceIsRunningSomewhere, kCMIODevicePropertyDeviceUID,
    kCMIODevicePropertyStreams, kCMIOHardwarePropertyDevices, kCMIOObjectPropertyElementMain, kCMIOObjectPropertyScopeGlobal, kCMIOObjectSystemObject,
};
use objc2_core_video::{
    CVPixelBuffer, CVPixelBufferPool, kCVPixelBufferHeightKey, kCVPixelBufferIOSurfacePropertiesKey, kCVPixelBufferPixelFormatTypeKey,
    kCVPixelBufferWidthKey, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange, kCVReturnSuccess,
};
use objc2_foundation::{NSBundle, NSError, NSObject, NSObjectProtocol, NSString};
use objc2_security::{SecCSFlags, SecCode, SecStaticCode, kSecCSSigningInformation, kSecCodeInfoTeamIdentifier};
use objc2_system_extensions::{
    OSSystemExtensionErrorCode, OSSystemExtensionErrorDomain, OSSystemExtensionManager, OSSystemExtensionProperties,
    OSSystemExtensionReplacementAction, OSSystemExtensionRequest, OSSystemExtensionRequestDelegate, OSSystemExtensionRequestResult,
};
use objc2_video_toolbox::{VTPixelTransferSession, VTSessionSetProperty, kVTPixelTransferPropertyKey_ScalingMode, kVTScalingMode_Letterbox};

use crate::PixelBuffer;
use crate::util::{is_main_thread, on_main};

/// What the app and its camera extension agree on.
pub struct VirtualCameraConstants;

impl VirtualCameraConstants {
    // Shared with CameraExtension/CameraProvider.swift. Keep in sync.
    pub const DEVICE_UID: &'static str = "6B2F3C7E-52C4-4C0B-9D7A-52454D4F5443";
    pub const WIDTH: usize = 1920;
    pub const HEIGHT: usize = 1080;
    /// The custom property the extension sets while an app has the camera open: `rmcu`.
    pub const IN_USE_SELECTOR: u32 = u32::from_be_bytes(*b"rmcu");

    /// The extension's bundle identifier: the app's, with `.CameraExtension`.
    pub fn extension_identifier() -> String {
        let app = NSBundle::mainBundle().bundleIdentifier().map(|identifier| identifier.to_string());
        app.unwrap_or_else(|| "com.remotemac.app".to_string()) + ".CameraExtension"
    }
}

/// A mutex that a panic somewhere else has not made unusable.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

unsafe extern "C-unwind" {
    /// CoreVideo's. (`objc2-core-video` has it only with its `objc2-io-surface` feature, which this crate
    /// does not turn on.) The surface behind a pixel buffer, not retained; null if there is none.
    fn CVPixelBufferGetIOSurface(pixel_buffer: &CVPixelBuffer) -> *mut c_void;
}

// Finding things in CoreMediaIO.

fn global_address(selector: CMIOObjectPropertySelector) -> CMIOObjectPropertyAddress {
    CMIOObjectPropertyAddress { mSelector: selector, mScope: kCMIOObjectPropertyScopeGlobal, mElement: kCMIOObjectPropertyElementMain }
}

fn object_ids(object: CMIOObjectID, selector: CMIOObjectPropertySelector) -> Vec<CMIOObjectID> {
    const ID_SIZE: usize = size_of::<CMIOObjectID>();
    let address = global_address(selector);
    let mut size: u32 = 0;
    // SAFETY: `address` and `size` are live locals; there is no qualifier.
    let status = unsafe { CMIOObjectGetPropertyDataSize(object, &address, 0, ptr::null(), &mut size) };
    if status != 0 || size == 0 {
        return Vec::new();
    }
    let mut ids: Vec<CMIOObjectID> = vec![0; size as usize / ID_SIZE];
    let mut used: u32 = 0;
    // SAFETY: `ids` has room for the number of bytes it is said to have; `address` and `used` are live locals.
    let status = unsafe {
        CMIOObjectGetPropertyData(object, &address, 0, ptr::null(), (ids.len() * ID_SIZE) as u32, &mut used, ids.as_mut_ptr().cast())
    };
    if status != 0 {
        return Vec::new();
    }
    ids.truncate(used as usize / ID_SIZE);
    ids
}

fn string_property(object: CMIOObjectID, selector: CMIOObjectPropertySelector) -> Option<String> {
    let address = global_address(selector);
    // SAFETY: `address` is a live local.
    if !unsafe { CMIOObjectHasProperty(object, &address) } {
        return None;
    }
    let mut value: *const CFString = ptr::null();
    let mut used: u32 = 0;
    let size = size_of::<*const CFString>() as u32;
    // SAFETY: a string property is delivered as one CFStringRef, which is what `value` has room for.
    let status = unsafe { CMIOObjectGetPropertyData(object, &address, 0, ptr::null(), size, &mut used, (&raw mut value).cast()) };
    if status != 0 {
        return None;
    }
    // SAFETY: the string comes with a reference that is the caller's to release.
    let value = unsafe { CFRetained::from_raw(NonNull::new(value.cast_mut())?) };
    Some(value.to_string())
}

fn u32_property(object: CMIOObjectID, selector: CMIOObjectPropertySelector) -> Option<u32> {
    let address = global_address(selector);
    // SAFETY: `address` is a live local.
    if !unsafe { CMIOObjectHasProperty(object, &address) } {
        return None;
    }
    let (mut value, mut used) = (0u32, 0u32);
    // SAFETY: a property of this kind is one 32-bit number, which is what `value` has room for.
    let status = unsafe { CMIOObjectGetPropertyData(object, &address, 0, ptr::null(), 4, &mut used, (&raw mut value).cast()) };
    (status == 0 && used == 4).then_some(value)
}

/// Whether any program at all has one of the camera's streams going: an app that shows its
/// picture, or one that feeds it.
fn running_somewhere(device: CMIODeviceID) -> bool {
    u32_property(device, kCMIODevicePropertyDeviceIsRunningSomewhere) == Some(1)
}

/// Whether this program has.
fn running_here(device: CMIODeviceID) -> bool {
    u32_property(device, kCMIODevicePropertyDeviceIsRunning) == Some(1)
}

fn find_device() -> Option<CMIODeviceID> {
    object_ids(kCMIOObjectSystemObject, kCMIOHardwarePropertyDevices)
        .into_iter()
        .find(|&id| string_property(id, kCMIODevicePropertyDeviceUID).as_deref() == Some(VirtualCameraConstants::DEVICE_UID))
}

/// The stream tells whoever copied its queue when it has taken a buffer out. Nothing here needs to know.
unsafe extern "C-unwind" fn queue_altered(_stream: CMIOStreamID, _token: *mut c_void, _ref_con: *mut c_void) {}

// The feeder.

/// How often a camera that is being fed is looked at for an app still showing it, and how
/// long the feed is closed to look. With nobody else the system says so 4 to 5 ms after the
/// sink closes (measured); with somebody it never does, and this is how long that's waited for.
const LOOK_EVERY: Duration = Duration::from_secs(2);
const LOOK_FOR: Duration = Duration::from_millis(30);
/// For how long after this stops feeding the system may still count it.
const SETTLES_IN: Duration = Duration::from_millis(100);

struct FeederState {
    /// Whether an app had the camera open when that was last found out, and when that was
    /// while the camera is being fed.
    wanted: bool,
    looked: Option<Instant>,
    /// When this last stopped feeding.
    stopped: Option<Instant>,
    device_id: CMIODeviceID,
    sink_stream_id: CMIOStreamID,
    queue: Option<CFRetained<CMSimpleQueue>>,
    started: bool,
    transfer: Option<CFRetained<VTPixelTransferSession>>,
    pool: Option<CFRetained<CVPixelBufferPool>>,
    format_description: Option<CFRetained<CMFormatDescription>>,
}

// SAFETY: the queue, the transfer session, the pool and the format description are reference
// counted atomically and belong to no thread; they are only used with the feeder's lock held,
// so one thread at a time.
unsafe impl Send for FeederState {}

/// Finds the RemoteMac Camera device and pushes decoded frames into its sink stream.
/// All methods are called from one thread (the session's camera worker); the lock is for the rest.
pub struct VirtualCameraFeeder {
    state: Mutex<FeederState>,
}

impl VirtualCameraFeeder {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(FeederState {
                wanted: false,
                looked: None,
                stopped: None,
                device_id: 0,
                sink_stream_id: 0,
                queue: None,
                started: false,
                transfer: None,
                pool: None,
                format_description: None,
            }),
        }
    }

    /// Whether the virtual camera exists on this Mac (the extension is installed and running).
    pub fn is_available() -> bool {
        find_device().is_some()
    }

    /// Whether any program has the virtual camera going: an app showing its picture, or a
    /// host feeding it. For a host to know whether to ask for a camera, [`is_wanted`] on its
    /// feeder, which leaves its own feeding out.
    ///
    /// [`is_wanted`]: Self::is_wanted
    pub fn is_in_use() -> bool {
        find_device().is_some_and(running_somewhere)
    }

    /// Whether an app has the virtual camera open, to be asked a few times a second: what a
    /// host tells its viewer, which sends its camera while it's so.
    ///
    /// The system says whether anyone has the camera going, and that is the answer until
    /// this feeds it. From then on the system's answer counts the feeding too, so every
    /// couple of seconds the sink is closed for a moment to see whether anyone is left, and
    /// opened again: under a frame's time with nobody, a frame's with somebody, and the
    /// extension goes on showing the last picture meanwhile.
    ///
    /// The extension's own count of the apps that have it open (`IN_USE_SELECTOR`) isn't
    /// asked. macOS gives a program the answer it first got for as long as it runs unless the
    /// extension announces each change, and one that doesn't may be what is installed.
    pub fn is_wanted(&self) -> bool {
        let mut state = lock(&self.state);
        if !state.started {
            let Some(device) = find_device() else { return false };
            // For a few milliseconds after this stops feeding, the system still counts it:
            // until that's over, what was last found out stands.
            if !running_here(device) && state.stopped.is_none_or(|at| at.elapsed() >= SETTLES_IN) {
                state.wanted = running_somewhere(device);
            }
            return state.wanted;
        }
        if state.looked.is_some_and(|at| at.elapsed() < LOOK_EVERY) {
            return state.wanted;
        }
        let device = state.device_id;
        Self::close(&mut state);
        let closed = Instant::now();
        let mut wanted = true;
        while closed.elapsed() < LOOK_FOR {
            if !running_somewhere(device) {
                wanted = false;
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        // If it won't open again, the next frame's `start` tries.
        Self::open(&mut state);
        state.wanted = wanted;
        state.looked = Some(Instant::now());
        wanted
    }

    /// Open the camera's sink. True if frames can be sent (already open counts).
    pub fn start(&self) -> bool {
        let mut state = lock(&self.state);
        if state.started {
            return true;
        }
        // Whoever has this started says an app wants the camera, or will have it regardless:
        // that's looked into after a while, not at once.
        state.looked = Some(Instant::now());
        let opened = Self::open(&mut state);
        if opened {
            // Said here, not in `open`: that is also how a look for who else has the camera ends.
            remotemac_core::info!("virtual camera sink started");
        }
        opened
    }

    fn open(state: &mut FeederState) -> bool {
        let Some(device) = find_device() else { return false };
        let streams = object_ids(device, kCMIODevicePropertyStreams);
        // The extension adds the source stream first and the sink second.
        if streams.len() < 2 {
            return false;
        }
        let sink = streams[1];
        let mut queue: *mut CMSimpleQueue = ptr::null_mut();
        // SAFETY: `queue` is a live local; the callback is a function that lives as long as the program and uses no context.
        let status = unsafe { CMIOStreamCopyBufferQueue(sink, Some(queue_altered), ptr::null_mut(), &mut queue) };
        let Some(queue) = NonNull::new(queue).filter(|_| status == 0) else {
            remotemac_core::error!("virtual camera: CMIOStreamCopyBufferQueue failed {status}");
            return false;
        };
        // SAFETY: a copied queue comes with a reference that is the caller's to release.
        let queue = unsafe { CFRetained::from_raw(queue) };
        // SAFETY: plain ids.
        let start_status = unsafe { CMIODeviceStartStream(device, sink) };
        if start_status != 0 {
            remotemac_core::error!("virtual camera: CMIODeviceStartStream failed {start_status}");
            return false;
        }
        state.queue = Some(queue);
        state.device_id = device;
        state.sink_stream_id = sink;
        state.started = true;
        true
    }

    pub fn stop(&self) {
        let mut state = lock(&self.state);
        if state.started {
            state.stopped = Some(Instant::now());
        }
        Self::close(&mut state);
        state.looked = None;
    }

    fn close(state: &mut FeederState) {
        if !state.started {
            return;
        }
        // SAFETY: plain ids.
        unsafe { CMIODeviceStopStream(state.device_id, state.sink_stream_id) };
        state.queue = None;
        state.started = false;
    }

    /// Show one frame. Any size and format: it is scaled and converted to what the camera delivers
    /// if it isn't already 1920×1080 4:2:0 (the extension's one advertised format).
    pub fn send(&self, source: &PixelBuffer) {
        let mut guard = lock(&self.state);
        let state = &mut *guard;
        if !state.started {
            return;
        }
        let Some(queue) = state.queue.as_deref() else { return };
        // SAFETY: `queue` is a live queue.
        if unsafe { queue.count() >= queue.capacity() } {
            return;
        }
        let (w, h) = (VirtualCameraConstants::WIDTH, VirtualCameraConstants::HEIGHT);
        let converted;
        let mut buffer = source.as_cv();
        if source.width() != w
            || source.height() != h
            || source.pixel_format() != kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
            // SAFETY: a live pixel buffer.
            || unsafe { CVPixelBufferGetIOSurface(source.as_cv()) }.is_null()
        {
            let Some(scaled) = convert(&mut state.pool, &mut state.transfer, source.as_cv()) else { return };
            converted = scaled;
            buffer = &converted;
        }
        let known = state.format_description.as_deref();
        // SAFETY: the description, if there is one, and the buffer are live objects.
        let matches = known.is_some_and(|known| unsafe { CMVideoFormatDescriptionMatchesImageBuffer(known, buffer) });
        if !matches {
            let mut description: *const CMFormatDescription = ptr::null();
            // SAFETY: `buffer` is a live pixel buffer and `description` a live local.
            unsafe { CMVideoFormatDescriptionCreateForImageBuffer(None, buffer, NonNull::from(&mut description)) };
            // SAFETY: a created description comes with a reference that is the caller's to release.
            state.format_description = NonNull::new(description.cast_mut()).map(|description| unsafe { CFRetained::from_raw(description) });
        }
        let Some(format_description) = state.format_description.as_deref() else { return };
        // SAFETY: making a time and reading the host clock have no preconditions; `kCMTimeInvalid` is a constant.
        let (duration, now, invalid) = unsafe { (CMTime::new(1, 30), CMClock::host_time_clock().time(), kCMTimeInvalid) };
        let mut timing = CMSampleTimingInfo { duration, presentationTimeStamp: now, decodeTimeStamp: invalid };
        let mut sample: *mut CMSampleBuffer = ptr::null_mut();
        // SAFETY: the buffer and the description are live, the data is ready so there is no callback, and
        // `timing` and `sample` are live locals.
        let status = unsafe {
            CMSampleBuffer::create_for_image_buffer(
                None,
                buffer,
                true,
                None,
                ptr::null_mut(),
                format_description,
                NonNull::from(&mut timing),
                NonNull::from(&mut sample),
            )
        };
        if status != 0 {
            return;
        }
        let Some(sample) = NonNull::new(sample) else { return };
        // The queue takes ownership of one retain; the extension's consumer releases it.
        // SAFETY: `queue` is a live queue with room, and `sample` a live sample buffer whose one reference goes with it.
        if unsafe { queue.enqueue(sample.cast()) } != 0 {
            // SAFETY: the queue did not take it, so its reference is still ours to release.
            drop(unsafe { CFRetained::from_raw(sample) });
        }
    }
}

impl Default for VirtualCameraFeeder {
    fn default() -> Self {
        Self::new()
    }
}

/// A copy of `source` in the camera's size and format, from the feeder's pool.
fn convert(
    pool: &mut Option<CFRetained<CVPixelBufferPool>>,
    transfer: &mut Option<CFRetained<VTPixelTransferSession>>,
    source: &CVPixelBuffer,
) -> Option<CFRetained<CVPixelBuffer>> {
    if pool.is_none() {
        let width = CFNumber::new_isize(VirtualCameraConstants::WIDTH as isize);
        let height = CFNumber::new_isize(VirtualCameraConstants::HEIGHT as isize);
        let format = CFNumber::new_i32(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange as i32);
        let surface = CFDictionary::<CFString, CFType>::empty();
        // SAFETY: constant strings of CoreVideo.
        let (width_key, height_key) = unsafe { (kCVPixelBufferWidthKey, kCVPixelBufferHeightKey) };
        // SAFETY: as above.
        let (format_key, surface_key) = unsafe { (kCVPixelBufferPixelFormatTypeKey, kCVPixelBufferIOSurfacePropertiesKey) };
        let keys = [width_key, height_key, format_key, surface_key];
        let values: [&CFType; 4] = [&width, &height, &format, &surface];
        let attributes = CFDictionary::<CFString, CFType>::from_slices(&keys, &values);
        let mut created: *mut CVPixelBufferPool = ptr::null_mut();
        // SAFETY: the attributes are strings to numbers and a dictionary, as CoreVideo expects; `created` is a live local.
        unsafe { CVPixelBufferPool::create(None, None, Some(attributes.as_ref()), NonNull::from(&mut created)) };
        // SAFETY: a created pool comes with a reference that is the caller's to release.
        *pool = NonNull::new(created).map(|created| unsafe { CFRetained::from_raw(created) });
    }
    if transfer.is_none() {
        let mut created: *mut VTPixelTransferSession = ptr::null_mut();
        // SAFETY: `created` is a live local.
        unsafe { VTPixelTransferSession::create(None, NonNull::from(&mut created)) };
        // SAFETY: a created session comes with a reference that is the caller's to release.
        *transfer = NonNull::new(created).map(|created| unsafe { CFRetained::from_raw(created) });
        if let Some(session) = transfer.as_deref() {
            // Letterbox rather than stretch if the source camera isn't 16:9.
            // SAFETY: a pixel transfer session is a VTSession, and the scaling mode's value is one of its strings.
            unsafe { VTSessionSetProperty(session, kVTPixelTransferPropertyKey_ScalingMode, Some(kVTScalingMode_Letterbox)) };
        }
    }
    let (pool, transfer) = (pool.as_deref()?, transfer.as_deref()?);
    let mut out: *mut CVPixelBuffer = ptr::null_mut();
    // SAFETY: `pool` is a live pool and `out` a live local.
    if unsafe { CVPixelBufferPool::create_pixel_buffer(None, pool, NonNull::from(&mut out)) } != kCVReturnSuccess {
        return None;
    }
    // SAFETY: a created buffer comes with a reference that is the caller's to release.
    let out = unsafe { CFRetained::from_raw(NonNull::new(out)?) };
    // SAFETY: the session and both buffers are live.
    if unsafe { transfer.transfer_image(source, &out) } != 0 {
        return None;
    }
    Some(out)
}

// The installer.

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExtensionStatus {
    Unknown,
    /// Asked for; the system is working on it.
    Requesting,
    /// The user has to allow it in System Settings.
    NeedsApproval,
    Installed,
    /// Takes effect after a restart.
    WillCompleteAfterReboot,
    Uninstalled,
    Failed(String),
}

struct RequestDelegateIvars {
    /// Called on the main queue.
    on_status: Box<dyn Fn(ExtensionStatus) + Send + Sync>,
    pending_is_uninstall: AtomicBool,
}

define_class!(
    // SAFETY: NSObject asks nothing of its subclasses, and this one has no `Drop`.
    #[unsafe(super(NSObject))]
    #[ivars = RequestDelegateIvars]
    struct RequestDelegate;

    unsafe impl NSObjectProtocol for RequestDelegate {}

    // SAFETY: the four required methods, with the types the protocol declares.
    unsafe impl OSSystemExtensionRequestDelegate for RequestDelegate {
        #[unsafe(method(request:actionForReplacingExtension:withExtension:))]
        fn request_action_for_replacing_extension(
            &self,
            _request: &OSSystemExtensionRequest,
            _existing: &OSSystemExtensionProperties,
            _extension: &OSSystemExtensionProperties,
        ) -> OSSystemExtensionReplacementAction {
            OSSystemExtensionReplacementAction::Replace
        }

        #[unsafe(method(requestNeedsUserApproval:))]
        fn request_needs_user_approval(&self, _request: &OSSystemExtensionRequest) {
            self.report(ExtensionStatus::NeedsApproval);
        }

        #[unsafe(method(request:didFinishWithResult:))]
        fn request_did_finish_with_result(&self, _request: &OSSystemExtensionRequest, _result: OSSystemExtensionRequestResult) {
            let uninstall = self.ivars().pending_is_uninstall.load(Ordering::SeqCst);
            self.report(if uninstall { ExtensionStatus::Uninstalled } else { ExtensionStatus::Installed });
        }

        #[unsafe(method(request:didFailWithError:))]
        fn request_did_fail_with_error(&self, _request: &OSSystemExtensionRequest, error: &NSError) {
            self.report(ExtensionStatus::Failed(failure_message(error)));
        }
    }
);

impl RequestDelegate {
    fn new(on_status: Box<dyn Fn(ExtensionStatus) + Send + Sync>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(RequestDelegateIvars { on_status, pending_is_uninstall: AtomicBool::new(false) });
        // SAFETY: NSObject's `init`, on an object whose instance variables are set.
        unsafe { msg_send![super(this), init] }
    }

    fn report(&self, status: ExtensionStatus) {
        // The system is the caller: a panic in the callback must not travel back into it.
        if catch_unwind(AssertUnwindSafe(|| (self.ivars().on_status)(status))).is_err() {
            remotemac_core::error!("camera extension: the status callback panicked");
        }
    }
}

/// What to tell the user when a request failed.
fn failure_message(error: &NSError) -> String {
    let mut message = error.localizedDescription().to_string();
    // SAFETY: a constant string of SystemExtensions.
    if &*error.domain() == unsafe { OSSystemExtensionErrorDomain } {
        match OSSystemExtensionErrorCode(error.code()) {
            OSSystemExtensionErrorCode::UnsupportedParentBundleLocation => message = "Move RemoteMac to the Applications folder first.".to_string(),
            OSSystemExtensionErrorCode::ExtensionNotFound => message = "This build doesn't include the camera extension.".to_string(),
            OSSystemExtensionErrorCode::CodeSignatureInvalid | OSSystemExtensionErrorCode::ValidationFailed => {
                message = "The camera extension isn't signed for this Mac.".to_string()
            }
            OSSystemExtensionErrorCode::RequestCanceled => message = "Cancelled.".to_string(),
            _ => {}
        }
    }
    message
}

/// Whether this program is signed by a developer team. Worked out once.
fn has_team_signature() -> bool {
    static SIGNED: OnceLock<bool> = OnceLock::new();
    *SIGNED.get_or_init(|| {
        let mut code: *mut SecCode = ptr::null_mut();
        // SAFETY: `code` is a live local.
        if unsafe { SecCode::copy_self(SecCSFlags::empty(), NonNull::from(&mut code)) } != 0 {
            return false;
        }
        let Some(code) = NonNull::new(code) else { return false };
        // SAFETY: a copied code object comes with a reference that is the caller's to release.
        let code = unsafe { CFRetained::from_raw(code) };
        let mut static_code: *const SecStaticCode = ptr::null();
        // SAFETY: `code` is live and `static_code` a live local.
        if unsafe { code.copy_static_code(SecCSFlags::empty(), NonNull::from(&mut static_code)) } != 0 {
            return false;
        }
        let Some(static_code) = NonNull::new(static_code.cast_mut()) else { return false };
        // SAFETY: as above.
        let static_code = unsafe { CFRetained::from_raw(static_code) };
        names_a_team(&static_code)
    })
}

/// Whether what `code` is signed with names a developer team (an ad-hoc signature names none).
fn names_a_team(code: &SecStaticCode) -> bool {
    let mut info: *const CFDictionary = ptr::null();
    // SAFETY: `code` is live and `info` a live local.
    if unsafe { SecCode::copy_signing_information(code, SecCSFlags(kSecCSSigningInformation), NonNull::from(&mut info)) } != 0 {
        return false;
    }
    let Some(info) = NonNull::new(info.cast_mut()) else { return false };
    // SAFETY: copied information comes with a reference that is the caller's to release.
    let info = unsafe { CFRetained::from_raw(info) };
    // SAFETY: the key is a constant string of Security; a dictionary of signing information has strings for keys.
    let team = unsafe { info.value(ptr::from_ref(kSecCodeInfoTeamIdentifier).cast()) };
    // SAFETY: what a dictionary of signing information holds are CoreFoundation objects, alive as long as it is.
    let Some(team) = (unsafe { team.cast::<CFType>().as_ref() }) else { return false };
    team.downcast_ref::<CFString>().is_some_and(|team| team.length() > 0)
}

/// Installs and removes the camera system extension embedded in the app.
pub struct CameraExtensionInstaller {
    /// A request only points at its delegate: this is what keeps it alive.
    delegate: Retained<RequestDelegate>,
}

impl CameraExtensionInstaller {
    /// `on_status` is called (on the main thread) as a request makes progress.
    pub fn new(on_status: impl Fn(ExtensionStatus) + Send + Sync + 'static) -> Self {
        Self { delegate: RequestDelegate::new(Box::new(on_status)) }
    }

    /// Whether this app has the extension inside it, signed so that the system will take it: it is
    /// in the bundle, and the app is signed by a developer team (the system refuses system
    /// extensions from ad-hoc signed apps).
    pub fn is_bundled() -> bool {
        let Some(bundle) = NSBundle::mainBundle().bundleURL().path() else { return false };
        let extension = PathBuf::from(bundle.to_string())
            .join(format!("Contents/Library/SystemExtensions/{}.systemextension", VirtualCameraConstants::extension_identifier()));
        has_team_signature() && extension.exists()
    }

    pub fn install(&self) {
        self.submit(false);
    }

    pub fn uninstall(&self) {
        self.submit(true);
    }

    /// Ask the system to activate or deactivate the extension. The request is made and handed in
    /// on the main thread, and what becomes of it is told to the delegate on the main queue.
    fn submit(&self, uninstall: bool) {
        let delegate = self.delegate.clone();
        let work = move || {
            delegate.ivars().pending_is_uninstall.store(uninstall, Ordering::SeqCst);
            let identifier = NSString::from_str(&VirtualCameraConstants::extension_identifier());
            let queue = DispatchQueue::main();
            // SAFETY: the identifier is a string and the queue the main queue; both outlive the calls.
            let request = unsafe {
                if uninstall {
                    OSSystemExtensionRequest::deactivationRequestForExtension_queue(&identifier, queue)
                } else {
                    OSSystemExtensionRequest::activationRequestForExtension_queue(&identifier, queue)
                }
            };
            // SAFETY: the delegate implements the protocol, and the installer keeps it alive; the
            // manager keeps the request.
            unsafe {
                request.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
                OSSystemExtensionManager::sharedManager().submitRequest(&request);
            }
        };
        if is_main_thread() { work() } else { on_main(work) }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use objc2::{ProtocolType, sel};
    use objc2_core_media::CMTimeFlags;
    use objc2_core_video::{
        CVPixelBufferCreate, CVPixelBufferGetBaseAddress, CVPixelBufferGetBaseAddressOfPlane, CVPixelBufferGetBytesPerRow,
        CVPixelBufferGetBytesPerRowOfPlane, CVPixelBufferGetHeight, CVPixelBufferGetPixelFormatType, CVPixelBufferGetWidth,
        CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress, kCVPixelFormatType_32BGRA,
    };
    use objc2_foundation::NSCocoaErrorDomain;

    use super::*;

    const CAMERA_FORMAT: u32 = kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;

    /// A pixel buffer with every byte of its first plane set to `value`.
    fn pixel_buffer(width: usize, height: usize, format: u32, with_surface: bool, value: u8) -> PixelBuffer {
        let surface = CFDictionary::<CFString, CFType>::empty();
        let values: [&CFType; 1] = [&surface];
        let attributes = CFDictionary::<CFString, CFType>::from_slices(&[unsafe { kCVPixelBufferIOSurfacePropertiesKey }], &values);
        let attributes = with_surface.then_some(attributes);
        let mut out: *mut CVPixelBuffer = ptr::null_mut();
        let status = unsafe { CVPixelBufferCreate(None, width, height, format, attributes.as_deref().map(|a| a.as_ref()), NonNull::from(&mut out)) };
        assert_eq!(status, kCVReturnSuccess);
        let buffer = unsafe { CFRetained::from_raw(NonNull::new(out).expect("a pixel buffer")) };
        unsafe {
            CVPixelBufferLockBaseAddress(&buffer, CVPixelBufferLockFlags(0));
            let planar = format == CAMERA_FORMAT;
            let (base, stride) = if planar {
                (CVPixelBufferGetBaseAddressOfPlane(&buffer, 0), CVPixelBufferGetBytesPerRowOfPlane(&buffer, 0))
            } else {
                (CVPixelBufferGetBaseAddress(&buffer), CVPixelBufferGetBytesPerRow(&buffer))
            };
            ptr::write_bytes(base.cast::<u8>(), value, stride * height);
            CVPixelBufferUnlockBaseAddress(&buffer, CVPixelBufferLockFlags(0));
        }
        PixelBuffer::new(buffer)
    }

    fn luma_at(buffer: &CVPixelBuffer, x: usize, y: usize) -> u8 {
        unsafe {
            CVPixelBufferLockBaseAddress(buffer, CVPixelBufferLockFlags::ReadOnly);
            let base = CVPixelBufferGetBaseAddressOfPlane(buffer, 0).cast::<u8>();
            let value = *base.add(y * CVPixelBufferGetBytesPerRowOfPlane(buffer, 0) + x);
            CVPixelBufferUnlockBaseAddress(buffer, CVPixelBufferLockFlags::ReadOnly);
            value
        }
    }

    fn has_surface(buffer: &CVPixelBuffer) -> bool {
        !unsafe { CVPixelBufferGetIOSurface(buffer) }.is_null()
    }

    /// A feeder that believes it has been started, with a queue of ours standing in for the camera's.
    fn started_feeder(capacity: i32) -> (VirtualCameraFeeder, CFRetained<CMSimpleQueue>) {
        let mut queue: *mut CMSimpleQueue = ptr::null_mut();
        assert_eq!(unsafe { CMSimpleQueue::create(None, capacity, NonNull::from(&mut queue)) }, 0);
        let queue = unsafe { CFRetained::from_raw(NonNull::new(queue).expect("a queue")) };
        let feeder = VirtualCameraFeeder::new();
        {
            let mut state = lock(&feeder.state);
            state.queue = Some(queue.clone());
            state.started = true;
        }
        (feeder, queue)
    }

    /// What the camera's side does: take a sample out, with the reference the queue held.
    fn take(queue: &CMSimpleQueue) -> Option<CFRetained<CMSampleBuffer>> {
        let sample = NonNull::new(unsafe { queue.dequeue() }.cast_mut().cast::<CMSampleBuffer>())?;
        assert_eq!(unsafe { sample.as_ref() }.retain_count(), 1, "the queue held the sample's only reference");
        Some(unsafe { CFRetained::from_raw(sample) })
    }

    fn image(sample: &CMSampleBuffer) -> CFRetained<CVPixelBuffer> {
        unsafe { sample.image_buffer() }.expect("a sample with a picture")
    }

    /// The signed code at `path`, as it is on disk.
    fn code_at(path: &str) -> Option<CFRetained<SecStaticCode>> {
        let url = objc2_core_foundation::CFURL::from_file_path(path)?;
        let mut code: *const SecStaticCode = ptr::null();
        if unsafe { SecStaticCode::create_with_path(&url, SecCSFlags::empty(), NonNull::from(&mut code)) } != 0 {
            return None;
        }
        Some(unsafe { CFRetained::from_raw(NonNull::new(code.cast_mut())?) })
    }

    #[test]
    fn a_team_signature_is_told_from_one_without_a_team() {
        // The test itself is signed by the linker, ad hoc.
        assert!(!has_team_signature());
        assert!(!CameraExtensionInstaller::is_bundled());
        // Apple's own programs name no team either.
        assert!(!names_a_team(&code_at("/bin/ls").expect("the code of /bin/ls")));
        // The Swift app, where it is installed, is signed by its developer's team.
        match code_at("/Applications/RemoteMac.app") {
            Some(app) => {
                println!("/Applications/RemoteMac.app names a team: {}", names_a_team(&app));
                assert!(names_a_team(&app));
            }
            None => println!("no /Applications/RemoteMac.app here: a team signature was not tried"),
        }
    }

    /// Only looks: the same questions `is_available` and `is_in_use` ask, and which stream is which.
    #[test]
    fn what_the_camera_answers_if_it_is_here() {
        let Some(device) = find_device() else {
            println!("no RemoteMac Camera on this Mac");
            assert!(!VirtualCameraFeeder::is_available() && !VirtualCameraFeeder::is_in_use());
            return;
        };
        assert_eq!(string_property(device, kCMIODevicePropertyDeviceUID).as_deref(), Some(VirtualCameraConstants::DEVICE_UID));
        let in_use = string_property(device, VirtualCameraConstants::IN_USE_SELECTOR);
        let streams = object_ids(device, kCMIODevicePropertyStreams);
        // 0 for a stream that takes pictures in (a sink), 1 for one that gives them out.
        let directions: Vec<Option<u32>> = streams
            .iter()
            .map(|&stream| {
                let address = global_address(objc2_core_media_io::kCMIOStreamPropertyDirection);
                let (mut direction, mut used) = (u32::MAX, 0u32);
                let status = unsafe { CMIOObjectGetPropertyData(stream, &address, 0, ptr::null(), 4, &mut used, (&raw mut direction).cast()) };
                (status == 0 && used == 4).then_some(direction)
            })
            .collect();
        println!("RemoteMac Camera is device {device}; `rmcu` = {in_use:?}; streams {streams:?}, directions {directions:?}");
        assert!(matches!(in_use.as_deref(), Some("0" | "1")), "{in_use:?}");
        println!("running somewhere: {}, in this program: {}", running_somewhere(device), running_here(device));
        assert!(!running_here(device), "nothing here has started it");
        assert_eq!(VirtualCameraFeeder::is_in_use(), running_somewhere(device));
        assert_eq!(streams.len(), 2);
        assert_eq!(directions, [Some(1), Some(0)], "the source first and the sink second");
    }

    #[test]
    fn the_constants_are_the_extensions() {
        assert_eq!(VirtualCameraConstants::IN_USE_SELECTOR, 0x726d_6375);
        assert_eq!(VirtualCameraConstants::IN_USE_SELECTOR, "rmcu".bytes().fold(0u32, |acc, b| acc << 8 | b as u32));
        // A test has no bundle identifier, so this is the fallback.
        assert_eq!(VirtualCameraConstants::extension_identifier(), "com.remotemac.app.CameraExtension");
    }

    #[test]
    fn a_frame_of_another_size_is_scaled_and_queued_with_its_timing() {
        let (feeder, queue) = started_feeder(2);
        let source = pixel_buffer(1280, 720, kCVPixelFormatType_32BGRA, true, 255);
        let before = unsafe { CMClock::host_time_clock().time().seconds() };
        feeder.send(&source);
        let after = unsafe { CMClock::host_time_clock().time().seconds() };
        assert_eq!(unsafe { queue.count() }, 1);
        let sample = take(&queue).expect("a queued sample");
        assert!(unsafe { sample.data_is_ready() });

        let picture = image(&sample);
        assert_ne!(CFRetained::as_ptr(&picture).as_ptr().cast_const(), ptr::from_ref(source.as_cv()));
        assert_eq!((CVPixelBufferGetWidth(&picture), CVPixelBufferGetHeight(&picture)), (1920, 1080));
        assert_eq!(CVPixelBufferGetPixelFormatType(&picture), CAMERA_FORMAT);
        assert!(has_surface(&picture));
        assert!(luma_at(&picture, 960, 540) > 200, "white stays white: {}", luma_at(&picture, 960, 540));

        let (duration, presentation, decode) = unsafe { (sample.duration(), sample.presentation_time_stamp(), sample.decode_time_stamp()) };
        assert_eq!(({ duration.value }, { duration.timescale }), (1, 30));
        assert!({ duration.flags }.contains(CMTimeFlags::Valid));
        assert!({ presentation.flags }.contains(CMTimeFlags::Valid));
        let shown = unsafe { presentation.seconds() };
        assert!(before <= shown && shown <= after, "{before} <= {shown} <= {after}");
        assert!(!{ decode.flags }.contains(CMTimeFlags::Valid));

        let description = unsafe { sample.format_description() }.expect("a format description");
        assert!(unsafe { CMVideoFormatDescriptionMatchesImageBuffer(&description, &picture) });
        // The description is kept for the frames that follow.
        let kept = lock(&feeder.state).format_description.clone().expect("a kept description");
        assert_eq!(CFRetained::as_ptr(&kept), CFRetained::as_ptr(&description));
    }

    #[test]
    fn a_frame_already_as_the_camera_wants_it_goes_untouched() {
        let (feeder, queue) = started_feeder(2);
        let source = pixel_buffer(1920, 1080, CAMERA_FORMAT, true, 128);
        feeder.send(&source);
        let sample = take(&queue).expect("a queued sample");
        assert_eq!(CFRetained::as_ptr(&image(&sample)).as_ptr().cast_const(), ptr::from_ref(source.as_cv()));
        let state = lock(&feeder.state);
        assert!(state.pool.is_none() && state.transfer.is_none(), "nothing was converted");
    }

    #[test]
    fn a_frame_without_a_surface_is_copied_into_one() {
        let (feeder, queue) = started_feeder(2);
        let source = pixel_buffer(1920, 1080, CAMERA_FORMAT, false, 128);
        assert!(!has_surface(source.as_cv()));
        feeder.send(&source);
        let picture = image(&take(&queue).expect("a queued sample"));
        assert_ne!(CFRetained::as_ptr(&picture).as_ptr().cast_const(), ptr::from_ref(source.as_cv()));
        assert!(has_surface(&picture));
        assert_eq!(luma_at(&picture, 960, 540), 128);
    }

    #[test]
    fn a_narrower_frame_is_letterboxed_not_stretched() {
        let (feeder, queue) = started_feeder(2);
        // 4:3 into 16:9: the picture is 1440 wide in the middle, with 240 of black on each side.
        let source = pixel_buffer(640, 480, kCVPixelFormatType_32BGRA, true, 255);
        feeder.send(&source);
        let picture = image(&take(&queue).expect("a queued sample"));
        assert!(luma_at(&picture, 960, 540) > 200, "the middle is the picture: {}", luma_at(&picture, 960, 540));
        assert!(luma_at(&picture, 300, 540) > 200, "and so is just inside its edge: {}", luma_at(&picture, 300, 540));
        assert!(luma_at(&picture, 100, 540) < 40, "the left bar is black: {}", luma_at(&picture, 100, 540));
        assert!(luma_at(&picture, 1820, 540) < 40, "the right bar is black: {}", luma_at(&picture, 1820, 540));
    }

    #[test]
    fn a_full_queue_drops_the_frame_and_nothing_is_sent_when_stopped() {
        let (feeder, queue) = started_feeder(2);
        let source = pixel_buffer(1920, 1080, CAMERA_FORMAT, true, 128);
        let references = source.as_cv().retain_count();
        for _ in 0..3 {
            feeder.send(&source);
        }
        assert_eq!(unsafe { queue.count() }, 2);
        while take(&queue).is_some() {}
        assert_eq!(source.as_cv().retain_count(), references, "nothing still holds the frame");

        // Stopped (as `stop` leaves it, without the call to the camera that isn't there).
        {
            let mut state = lock(&feeder.state);
            state.queue = None;
            state.started = false;
        }
        feeder.send(&source);
        assert_eq!(unsafe { queue.count() }, 0);
        // And one that was never started.
        VirtualCameraFeeder::new().send(&source);
    }

    #[test]
    fn the_delegate_tells_what_the_system_tells_it() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let installer = CameraExtensionInstaller::new({
            let seen = seen.clone();
            move |status| seen.lock().unwrap().push(status)
        });
        let delegate = &*installer.delegate;

        // Objects for the arguments; never handed to the system.
        let (request, properties) = unsafe { (OSSystemExtensionRequest::new(), OSSystemExtensionProperties::new()) };
        // What the system calls is there to be called.
        for selector in [
            sel!(request:actionForReplacingExtension:withExtension:),
            sel!(requestNeedsUserApproval:),
            sel!(request:didFinishWithResult:),
            sel!(request:didFailWithError:),
        ] {
            assert!(delegate.respondsToSelector(selector), "{selector:?}");
        }
        // The framework (loaded: its classes above exist) may not carry the protocol itself, only its
        // header does; then there is nothing to conform to, and nothing that could ask whether we do.
        let protocol = <dyn OSSystemExtensionRequestDelegate>::protocol();
        println!("OSSystemExtensionRequestDelegate is in the runtime: {}", protocol.is_some());
        if let Some(protocol) = protocol {
            assert!(delegate.conformsToProtocol(protocol));
        }
        let system_error =
            |code: OSSystemExtensionErrorCode| unsafe { NSError::errorWithDomain_code_userInfo(OSSystemExtensionErrorDomain, code.0, None) };
        // Each of these goes through the Objective-C runtime, as a call from the system does.
        unsafe {
            let action = delegate.request_actionForReplacingExtension_withExtension(&request, &properties, &properties);
            assert_eq!(action, OSSystemExtensionReplacementAction::Replace);

            delegate.requestNeedsUserApproval(&request);
            delegate.request_didFinishWithResult(&request, OSSystemExtensionRequestResult::Completed);
            delegate.request_didFinishWithResult(&request, OSSystemExtensionRequestResult::WillCompleteAfterReboot);
            delegate.ivars().pending_is_uninstall.store(true, Ordering::SeqCst);
            delegate.request_didFinishWithResult(&request, OSSystemExtensionRequestResult::Completed);

            delegate.request_didFailWithError(&request, &system_error(OSSystemExtensionErrorCode::UnsupportedParentBundleLocation));
            delegate.request_didFailWithError(&request, &system_error(OSSystemExtensionErrorCode::ExtensionNotFound));
            delegate.request_didFailWithError(&request, &system_error(OSSystemExtensionErrorCode::CodeSignatureInvalid));
            delegate.request_didFailWithError(&request, &system_error(OSSystemExtensionErrorCode::ValidationFailed));
            delegate.request_didFailWithError(&request, &system_error(OSSystemExtensionErrorCode::RequestCanceled));
        }
        let failed = |message: &str| ExtensionStatus::Failed(message.to_string());
        assert_eq!(
            *seen.lock().unwrap(),
            [
                ExtensionStatus::NeedsApproval,
                ExtensionStatus::Installed,
                ExtensionStatus::Installed,
                ExtensionStatus::Uninstalled,
                failed("Move RemoteMac to the Applications folder first."),
                failed("This build doesn't include the camera extension."),
                failed("The camera extension isn't signed for this Mac."),
                failed("The camera extension isn't signed for this Mac."),
                failed("Cancelled."),
            ]
        );

        // Anything else is told in the system's own words.
        let other = system_error(OSSystemExtensionErrorCode::MissingEntitlement);
        assert_eq!(failure_message(&other), other.localizedDescription().to_string());
        // The codes mean what they mean only in the system extension domain.
        let elsewhere = unsafe { NSError::errorWithDomain_code_userInfo(NSCocoaErrorDomain, OSSystemExtensionErrorCode::ExtensionNotFound.0, None) };
        assert_eq!(failure_message(&elsewhere), elsewhere.localizedDescription().to_string());
        assert_ne!(failure_message(&elsewhere), "This build doesn't include the camera extension.");
    }

    #[test]
    fn a_callback_that_panics_stays_in_rust() {
        let installer = CameraExtensionInstaller::new(|_| panic!("on purpose"));
        let request = unsafe { OSSystemExtensionRequest::new() };
        unsafe { installer.delegate.requestNeedsUserApproval(&request) };
    }
}
