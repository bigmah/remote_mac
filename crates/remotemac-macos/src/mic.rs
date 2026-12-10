//! The microphone apps on the host see: an audio driver with two devices, one that apps record
//! from and one that the viewer's microphone is played into. And muting the host's speakers.
//! (Port of `App/Sources/Host/VirtualMic.swift`; the driver is `AudioDriver/RemoteMacAudio.c`.)

use std::cell::UnsafeCell;
use std::ffi::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use objc2::AnyThread;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::AnyObject;
use objc2_audio_toolbox::{
    AURenderCallbackStruct, AudioComponentDescription, AudioComponentFindNext, AudioComponentInstanceDispose, AudioComponentInstanceNew,
    AudioOutputUnitStart, AudioOutputUnitStop, AudioUnit, AudioUnitInitialize, AudioUnitRenderActionFlags, AudioUnitSetProperty, AudioUnitUninitialize,
    kAudioOutputUnitProperty_CurrentDevice, kAudioUnitManufacturer_Apple, kAudioUnitProperty_SetRenderCallback, kAudioUnitProperty_StreamFormat,
    kAudioUnitScope_Global, kAudioUnitScope_Input, kAudioUnitSubType_HALOutput, kAudioUnitType_Output,
};
use objc2_core_audio::{
    AudioDeviceID, AudioObjectGetPropertyData, AudioObjectHasProperty, AudioObjectID, AudioObjectPropertyAddress, AudioObjectPropertyScope,
    AudioObjectPropertySelector, AudioObjectSetPropertyData, kAudioDevicePropertyBufferFrameSize, kAudioDevicePropertyDeviceIsRunningSomewhere,
    kAudioDevicePropertyMute, kAudioDevicePropertyScopeOutput, kAudioHardwarePropertyDefaultOutputDevice, kAudioHardwarePropertyTranslateUIDToDevice,
    kAudioObjectPropertyElementMain, kAudioObjectPropertyScopeGlobal, kAudioObjectSystemObject, kAudioObjectUnknown,
};
use objc2_core_audio_types::{
    AudioBufferList, AudioStreamBasicDescription, AudioTimeStamp, kAudioFormatFlagIsFloat, kAudioFormatFlagIsPacked, kAudioFormatFlagsNativeEndian,
    kAudioFormatLinearPCM,
};
use objc2_core_foundation::CFString;
use objc2_foundation::{NSAppleScript, NSAppleScriptErrorMessage, NSAppleScriptErrorNumber, NSBundle, NSDictionary, NSNumber, NSString};

use remotemac_core::{AudioJitterBuffer, AudioWire};

/// A mutex that a panic somewhere else has not made unusable.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn address(selector: AudioObjectPropertySelector, scope: AudioObjectPropertyScope) -> AudioObjectPropertyAddress {
    AudioObjectPropertyAddress { mSelector: selector, mScope: scope, mElement: kAudioObjectPropertyElementMain }
}

/// Read a property that is one plain value (an id, a flag). `None` if the object won't give it.
fn get_property<T: Copy>(object: AudioObjectID, mut address: AudioObjectPropertyAddress, mut value: T) -> Option<T> {
    let mut size = size_of::<T>() as u32;
    let (address, size, data) = (NonNull::from(&mut address), NonNull::from(&mut size), NonNull::from(&mut value).cast());
    // SAFETY: the three point at live locals, and `value` has the size it is said to have.
    let status = unsafe { AudioObjectGetPropertyData(object, address, 0, ptr::null(), size, data) };
    (status == 0).then_some(value)
}

/// Write a property that is one plain value. What Core Audio answers: 0 if it took it.
fn set_property<T: Copy>(object: AudioObjectID, mut address: AudioObjectPropertyAddress, mut value: T) -> i32 {
    let (address, data) = (NonNull::from(&mut address), NonNull::from(&mut value).cast());
    // SAFETY: both point at live locals, and `value` has the size it is said to have.
    unsafe { AudioObjectSetPropertyData(object, address, 0, ptr::null(), size_of::<T>() as u32, data) }
}

/// Set a property of an audio unit's element 0 to one plain value. What the unit answers: 0 if it took it.
///
/// # Safety
/// `unit` must be a live audio unit, and `T` the type the property is.
unsafe fn set_unit_property<T>(unit: AudioUnit, property: u32, scope: u32, value: &T) -> i32 {
    // SAFETY: `unit` is live (the caller's word), and `value` a live value of the size it is said to have.
    unsafe { AudioUnitSetProperty(unit, property, scope, 0, ptr::from_ref(value).cast(), size_of::<T>() as u32) }
}

/// Core Audio helpers for the virtual microphone driver (see `AudioDriver/RemoteMacAudio.c`).
pub struct VirtualMic;

impl VirtualMic {
    pub const MICROPHONE_UID: &'static str = "RemoteMacMicrophone_UID";
    pub const FEED_UID: &'static str = "RemoteMacMicFeed_UID";
    pub const DRIVER_NAME: &'static str = "RemoteMacAudio.driver";
    pub const INSTALL_DIRECTORY: &'static str = "/Library/Audio/Plug-Ins/HAL";

    /// The audio device with this UID, if there is one.
    pub fn device(uid: &str) -> Option<u32> {
        let mut address = address(kAudioHardwarePropertyTranslateUIDToDevice, kAudioObjectPropertyScopeGlobal);
        let uid = CFString::from_str(uid);
        let qualifier: *const CFString = &*uid;
        let mut id: AudioDeviceID = kAudioObjectUnknown;
        let mut size = size_of::<AudioDeviceID>() as u32;
        // SAFETY: the qualifier is one CFStringRef, alive for the call; `address`, `size` and `id` are live
        // locals, and `id` has the size it is said to have.
        let status = unsafe {
            AudioObjectGetPropertyData(
                kAudioObjectSystemObject as AudioObjectID,
                NonNull::from(&mut address),
                size_of::<*const CFString>() as u32,
                (&raw const qualifier).cast(),
                NonNull::from(&mut size),
                NonNull::from(&mut id).cast(),
            )
        };
        (status == 0 && id != kAudioObjectUnknown).then_some(id)
    }

    /// Whether both of the driver's devices exist: the driver is loaded.
    pub fn is_available() -> bool {
        Self::device(Self::FEED_UID).is_some() && Self::device(Self::MICROPHONE_UID).is_some()
    }

    pub fn is_installed_on_disk() -> bool {
        Path::new(&installed_driver()).exists()
    }

    /// The driver inside the app, if it was built with one.
    pub fn bundled_driver_path() -> Option<PathBuf> {
        let resources = NSBundle::mainBundle().resourceURL()?.path()?;
        let driver = PathBuf::from(resources.to_string()).join(Self::DRIVER_NAME);
        driver.exists().then_some(driver)
    }

    /// Whether an app is recording from the virtual microphone.
    pub fn is_in_use() -> bool {
        let Some(mic) = Self::device(Self::MICROPHONE_UID) else { return false };
        let running = get_property(mic, address(kAudioDevicePropertyDeviceIsRunningSomewhere, kAudioObjectPropertyScopeGlobal), 0u32);
        running.is_some_and(|running| running != 0)
    }

    /// Copy the driver into place and restart the audio system (asks for an administrator's
    /// password). An error says what went wrong.
    pub fn install() -> Result<(), String> {
        let Some(source) = Self::bundled_driver_path() else { return Err("This build doesn't include the audio driver.".to_string()) };
        run_privileged(&install_command(&source.to_string_lossy()))
    }

    pub fn uninstall() -> Result<(), String> {
        run_privileged(&uninstall_command())
    }
}

/// Where the driver goes.
fn installed_driver() -> String {
    format!("{}/{}", VirtualMic::INSTALL_DIRECTORY, VirtualMic::DRIVER_NAME)
}

fn install_command(source: &str) -> String {
    let destination = installed_driver();
    format!(
        "/bin/mkdir -p {} && /bin/rm -rf {} && /bin/cp -R {} {} && /usr/sbin/chown -R root:wheel {} && /usr/bin/killall coreaudiod",
        quote(VirtualMic::INSTALL_DIRECTORY),
        quote(&destination),
        quote(source),
        quote(&destination),
        quote(&destination),
    )
}

fn uninstall_command() -> String {
    format!("/bin/rm -rf {} && /usr/bin/killall coreaudiod", quote(&installed_driver()))
}

/// One word for the shell, whatever is in it.
fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// The AppleScript that runs a shell command as root, after asking for an administrator's password.
fn privileged_script(shell: &str) -> String {
    let escaped = shell.replace('\\', "\\\\").replace('"', "\\\"");
    format!("do shell script \"{escaped}\" with administrator privileges")
}

fn run_privileged(shell: &str) -> Result<(), String> {
    autoreleasepool(|_| {
        let script = NSAppleScript::initWithSource(NSAppleScript::alloc(), &NSString::from_str(&privileged_script(shell)));
        let mut error: Option<Retained<NSDictionary<NSString, AnyObject>>> = None;
        if let Some(script) = script {
            // SAFETY: `error` is a live local for the script to leave what went wrong in.
            unsafe { script.executeAndReturnError(Some(&mut error)) };
        }
        let Some(error) = error else { return Ok(()) };
        // SAFETY: constant strings of Foundation.
        let (number_key, message_key) = unsafe { (NSAppleScriptErrorNumber, NSAppleScriptErrorMessage) };
        let number = error.objectForKey(number_key).and_then(|number| number.downcast::<NSNumber>().ok());
        if number.is_some_and(|number| number.integerValue() == -128) {
            return Err("Cancelled.".to_string());
        }
        let message = error.objectForKey(message_key).and_then(|message| message.downcast::<NSString>().ok());
        Err(message.map_or_else(|| "Installation failed.".to_string(), |message| message.to_string()))
    })
}

struct MuterState {
    device: AudioDeviceID,
    previous: Option<u32>,
}

/// Mutes this Mac's speakers for the length of a session (the sound is still captured and sent
/// to the viewer), and puts them back as they were.
pub struct SpeakerMuter {
    state: Mutex<MuterState>,
}

impl SpeakerMuter {
    pub fn new() -> Self {
        Self { state: Mutex::new(MuterState { device: 0, previous: None }) }
    }

    fn mute_address() -> AudioObjectPropertyAddress {
        address(kAudioDevicePropertyMute, kAudioDevicePropertyScopeOutput)
    }

    pub fn mute(&self) {
        let mut state = lock(&self.state);
        if state.previous.is_some() {
            return;
        }
        let default_output = address(kAudioHardwarePropertyDefaultOutputDevice, kAudioObjectPropertyScopeGlobal);
        let id = get_property::<AudioDeviceID>(kAudioObjectSystemObject as AudioObjectID, default_output, 0);
        let Some(id) = id.filter(|&id| id != 0) else { return };
        let mut mute = Self::mute_address();
        // SAFETY: `mute` is a live local.
        if !unsafe { AudioObjectHasProperty(id, NonNull::from(&mut mute)) } {
            return;
        }
        let Some(current) = get_property(id, mute, 0u32) else { return };
        if set_property(id, mute, 1u32) != 0 {
            return;
        }
        state.device = id;
        state.previous = Some(current);
    }

    pub fn restore(&self) {
        let mut state = lock(&self.state);
        let Some(value) = state.previous.take() else { return };
        set_property(state.device, Self::mute_address(), value);
    }
}

impl Default for SpeakerMuter {
    fn default() -> Self {
        Self::new()
    }
}

/// The most frames one render is given from the jitter buffer; the rest of a longer one is silence.
const SCRATCH_FRAMES: usize = 8192;

/// What the render callback works with. It lives until the unit that calls it is gone.
struct RenderContext {
    source: Arc<AudioJitterBuffer>,
    scratch: UnsafeCell<Box<[f32]>>,
}

// SAFETY: `scratch` is only touched by the render callback, which an audio unit calls from one
// thread at a time, and only one unit at a time has this context (the old one is disposed of
// before a new one is made).
unsafe impl Sync for RenderContext {}

/// An audio unit that is ours alone.
struct Unit(AudioUnit);

// SAFETY: an audio unit belongs to no thread; it is only used with the output's lock held.
unsafe impl Send for Unit {}

/// Plays a mono jitter buffer into a specific Core Audio device through an output AudioUnit.
/// On the host this is how the viewer's microphone reaches the hidden "Mic Feed" device.
pub struct AudioDeviceOutput {
    unit: Mutex<Option<Unit>>,
    context: Arc<RenderContext>,
    running: AtomicBool,
}

impl AudioDeviceOutput {
    /// `source` must be mono: each of its samples goes to both channels of the device.
    pub fn new(source: Arc<AudioJitterBuffer>) -> Self {
        assert!(source.channels == 1, "AudioDeviceOutput plays a mono jitter buffer");
        let scratch = UnsafeCell::new(vec![0.0f32; SCRATCH_FRAMES].into_boxed_slice());
        Self { unit: Mutex::new(None), context: Arc::new(RenderContext { source, scratch }), running: AtomicBool::new(false) }
    }

    /// Whether it is playing.
    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    /// Start playing to the device with this id. False if it could not be started.
    pub fn start(&self, device_id: u32) -> bool {
        let mut slot = lock(&self.unit);
        self.stop_unit(&mut slot);
        let mut description = AudioComponentDescription {
            componentType: kAudioUnitType_Output,
            componentSubType: kAudioUnitSubType_HALOutput,
            componentManufacturer: kAudioUnitManufacturer_Apple,
            componentFlags: 0,
            componentFlagsMask: 0,
        };
        // SAFETY: `description` is a live local; a null component starts the search from the beginning.
        let component = unsafe { AudioComponentFindNext(ptr::null_mut(), NonNull::from(&mut description)) };
        if component.is_null() {
            return false;
        }
        let mut unit: AudioUnit = ptr::null_mut();
        // SAFETY: `component` was just found and `unit` is a live local.
        if unsafe { AudioComponentInstanceNew(component, NonNull::from(&mut unit)) } != 0 || unit.is_null() {
            return false;
        }

        let device: AudioDeviceID = device_id;
        // SAFETY: `unit` is the live unit just made, and the property a device id.
        let mut status = unsafe { set_unit_property(unit, kAudioOutputUnitProperty_CurrentDevice, kAudioUnitScope_Global, &device) };
        // A small IO buffer keeps the added microphone latency to a few milliseconds.
        let frames: u32 = 256;
        set_property(device_id, address(kAudioDevicePropertyBufferFrameSize, kAudioObjectPropertyScopeGlobal), frames);

        let format = AudioStreamBasicDescription {
            mSampleRate: AudioWire::SAMPLE_RATE,
            mFormatID: kAudioFormatLinearPCM,
            mFormatFlags: kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked | kAudioFormatFlagsNativeEndian,
            mBytesPerPacket: 8,
            mFramesPerPacket: 1,
            mBytesPerFrame: 8,
            mChannelsPerFrame: 2,
            mBitsPerChannel: 32,
            mReserved: 0,
        };
        if status == 0 {
            // SAFETY: `unit` is a live unit, and the property a stream description.
            status = unsafe { set_unit_property(unit, kAudioUnitProperty_StreamFormat, kAudioUnitScope_Input, &format) };
        }
        let callback = AURenderCallbackStruct { inputProc: Some(render), inputProcRefCon: Arc::as_ptr(&self.context).cast_mut().cast() };
        if status == 0 {
            // SAFETY: `unit` is a live unit, and the property a callback struct. The context it points at
            // outlives the unit: the unit is disposed of in `stop`, which `drop` calls before the context goes.
            status = unsafe { set_unit_property(unit, kAudioUnitProperty_SetRenderCallback, kAudioUnitScope_Input, &callback) };
        }
        if status == 0 {
            // SAFETY: `unit` is a live unit.
            status = unsafe { AudioUnitInitialize(unit) };
        }
        if status == 0 {
            // SAFETY: `unit` is a live, initialised unit.
            status = unsafe { AudioOutputUnitStart(unit) };
        }
        if status != 0 {
            remotemac_core::error!("mic feed output failed to start: {status}");
            // SAFETY: `unit` is a live unit that nothing else knows of; this is the end of it.
            unsafe { AudioComponentInstanceDispose(unit) };
            return false;
        }
        *slot = Some(Unit(unit));
        self.running.store(true, Ordering::SeqCst);
        true
    }

    pub fn stop(&self) {
        self.stop_unit(&mut lock(&self.unit));
    }

    fn stop_unit(&self, slot: &mut Option<Unit>) {
        let Some(Unit(unit)) = slot.take() else { return };
        // SAFETY: `unit` is the live unit `start` made; after this nothing has it. Stopping waits for a render
        // in progress, so the callback is not running when the unit, and later the context, go away.
        unsafe {
            AudioOutputUnitStop(unit);
            AudioUnitUninitialize(unit);
            AudioComponentInstanceDispose(unit);
        }
        self.running.store(false, Ordering::SeqCst);
    }
}

impl Drop for AudioDeviceOutput {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Fills the unit's buffer from the jitter buffer: each mono sample to both channels.
/// On the audio device's real-time thread: no locks, no allocation, nothing that can wait.
unsafe extern "C-unwind" fn render(
    ref_con: NonNull<c_void>,
    _action_flags: NonNull<AudioUnitRenderActionFlags>,
    _time_stamp: NonNull<AudioTimeStamp>,
    _bus_number: u32,
    frame_count: u32,
    io_data: *mut AudioBufferList,
) -> i32 {
    // SAFETY: the list, if there is one, is the unit's own, valid for the length of this call.
    let Some(list) = (unsafe { io_data.as_ref() }) else { return 0 };
    let data = list.mBuffers[0].mData.cast::<f32>();
    if data.is_null() {
        return 0;
    }
    let frames = frame_count as usize;
    // SAFETY: the unit was given an interleaved two-channel `f32` format, so its one buffer holds
    // `frame_count` frames of two samples each, and it is ours to fill until this call returns.
    let out = unsafe { std::slice::from_raw_parts_mut(data, frames * 2) };
    // SAFETY: `ref_con` is the context given with the callback, which outlives the unit.
    let context = unsafe { ref_con.cast::<RenderContext>().as_ref() };
    // The audio system is the caller: a panic must not travel back into it.
    let filled = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: only the render callback touches `scratch`, and the unit calls it from one thread at a time.
        let scratch = unsafe { &mut *context.scratch.get() };
        let n = frames.min(SCRATCH_FRAMES);
        let mono = &mut scratch[..n];
        context.source.pull(mono);
        for (pair, &v) in out.chunks_exact_mut(2).zip(mono.iter()) {
            pair[0] = v;
            pair[1] = v;
        }
        n
    }));
    out[filled.unwrap_or(0) * 2..].fill(0.0);
    0
}

#[cfg(test)]
mod tests {
    use objc2_core_audio_types::AudioBuffer;

    use super::*;

    const BUNDLED: &str = "/Applications/RemoteMac.app/Contents/Resources/RemoteMacAudio.driver";
    /// A place with everything in it that either layer of quoting has to deal with.
    const AWKWARD: &str = "/Users/o'brien/My \"Apps\"/Remote\\Mac.app/Contents/Resources/RemoteMacAudio.driver";

    /// What the Swift app's own code makes of the same paths (its `quote`, `install`, `uninstall`
    /// and `runPrivileged`, run with a `print` in place of the script).
    #[test]
    fn the_commands_are_the_swift_apps_to_the_letter() {
        assert_eq!(
            install_command(BUNDLED),
            "/bin/mkdir -p '/Library/Audio/Plug-Ins/HAL' && /bin/rm -rf '/Library/Audio/Plug-Ins/HAL/RemoteMacAudio.driver' && \
             /bin/cp -R '/Applications/RemoteMac.app/Contents/Resources/RemoteMacAudio.driver' '/Library/Audio/Plug-Ins/HAL/RemoteMacAudio.driver' && \
             /usr/sbin/chown -R root:wheel '/Library/Audio/Plug-Ins/HAL/RemoteMacAudio.driver' && /usr/bin/killall coreaudiod"
        );
        assert_eq!(
            privileged_script(&install_command(BUNDLED)),
            "do shell script \"/bin/mkdir -p '/Library/Audio/Plug-Ins/HAL' && /bin/rm -rf '/Library/Audio/Plug-Ins/HAL/RemoteMacAudio.driver' && \
             /bin/cp -R '/Applications/RemoteMac.app/Contents/Resources/RemoteMacAudio.driver' '/Library/Audio/Plug-Ins/HAL/RemoteMacAudio.driver' && \
             /usr/sbin/chown -R root:wheel '/Library/Audio/Plug-Ins/HAL/RemoteMacAudio.driver' && /usr/bin/killall coreaudiod\" with administrator privileges"
        );
        assert_eq!(
            install_command(AWKWARD),
            r#"/bin/mkdir -p '/Library/Audio/Plug-Ins/HAL' && /bin/rm -rf '/Library/Audio/Plug-Ins/HAL/RemoteMacAudio.driver' && /bin/cp -R '/Users/o'\''brien/My "Apps"/Remote\Mac.app/Contents/Resources/RemoteMacAudio.driver' '/Library/Audio/Plug-Ins/HAL/RemoteMacAudio.driver' && /usr/sbin/chown -R root:wheel '/Library/Audio/Plug-Ins/HAL/RemoteMacAudio.driver' && /usr/bin/killall coreaudiod"#
        );
        assert_eq!(
            privileged_script(&install_command(AWKWARD)),
            r#"do shell script "/bin/mkdir -p '/Library/Audio/Plug-Ins/HAL' && /bin/rm -rf '/Library/Audio/Plug-Ins/HAL/RemoteMacAudio.driver' && /bin/cp -R '/Users/o'\\''brien/My \"Apps\"/Remote\\Mac.app/Contents/Resources/RemoteMacAudio.driver' '/Library/Audio/Plug-Ins/HAL/RemoteMacAudio.driver' && /usr/sbin/chown -R root:wheel '/Library/Audio/Plug-Ins/HAL/RemoteMacAudio.driver' && /usr/bin/killall coreaudiod" with administrator privileges"#
        );
        assert_eq!(uninstall_command(), "/bin/rm -rf '/Library/Audio/Plug-Ins/HAL/RemoteMacAudio.driver' && /usr/bin/killall coreaudiod");
        assert_eq!(
            privileged_script(&uninstall_command()),
            "do shell script \"/bin/rm -rf '/Library/Audio/Plug-Ins/HAL/RemoteMacAudio.driver' && /usr/bin/killall coreaudiod\" with administrator privileges"
        );
    }

    /// The same six strings, one a line, in the order the Swift check prints them: for `diff`.
    #[test]
    fn print_the_commands() {
        for path in [BUNDLED, AWKWARD] {
            println!("{}", install_command(path));
            println!("{}", privileged_script(&install_command(path)));
        }
        println!("{}", uninstall_command());
        println!("{}", privileged_script(&uninstall_command()));
    }

    fn context(source: Arc<AudioJitterBuffer>) -> RenderContext {
        RenderContext { source, scratch: UnsafeCell::new(vec![0.0f32; SCRATCH_FRAMES].into_boxed_slice()) }
    }

    /// Call the render callback as the unit does, for `frames` frames, into a buffer of something else.
    fn render_frames(context: &RenderContext, frames: usize) -> Vec<f32> {
        let mut out = vec![f32::NAN; frames * 2];
        let buffer = AudioBuffer { mNumberChannels: 2, mDataByteSize: (frames * 8) as u32, mData: out.as_mut_ptr().cast() };
        let mut list = AudioBufferList { mNumberBuffers: 1, mBuffers: [buffer] };
        let mut flags = AudioUnitRenderActionFlags(0);
        // SAFETY: a time stamp is plain numbers; the callback does not look at it.
        let mut time: AudioTimeStamp = unsafe { std::mem::zeroed() };
        let (ref_con, flags, time) = (NonNull::from(context).cast(), NonNull::from(&mut flags), NonNull::from(&mut time));
        assert_eq!(unsafe { render(ref_con, flags, time, 0, frames as u32, &mut list) }, 0);
        out
    }

    /// A mono buffer holding exactly its target (25 ms), so that the first pull plays at once and unchanged.
    fn primed() -> (Arc<AudioJitterBuffer>, Vec<f32>) {
        let jitter = Arc::new(AudioJitterBuffer::new(1, 25.0));
        let ramp: Vec<f32> = (0..1200).map(|i| (i + 1) as f32 / 2400.0).collect();
        for (seq, packet) in ramp.chunks(AudioWire::FRAMES_PER_PACKET).enumerate() {
            jitter.push_f32(seq as u32, packet);
        }
        (jitter, ramp)
    }

    #[test]
    fn each_sample_goes_to_both_channels() {
        let (jitter, ramp) = primed();
        let out = render_frames(&context(jitter), 256);
        for (i, pair) in out.chunks_exact(2).enumerate() {
            assert_eq!((pair[0], pair[1]), (ramp[i], ramp[i]), "frame {i}");
        }
    }

    #[test]
    fn an_empty_buffer_plays_silence() {
        let out = render_frames(&context(Arc::new(AudioJitterBuffer::new(1, 25.0))), 256);
        assert!(out.iter().all(|&v| v == 0.0));
    }

    #[test]
    fn a_render_longer_than_the_scratch_ends_in_silence() {
        let (jitter, ramp) = primed();
        let frames = SCRATCH_FRAMES + 808;
        let out = render_frames(&context(jitter), frames);
        // What was buffered, then the jitter buffer's own silence, then (past the scratch) ours.
        assert_eq!((out[0], out[1]), (ramp[0], ramp[0]));
        assert_eq!((out[2 * 1199], out[2 * 1199 + 1]), (ramp[1199], ramp[1199]));
        assert!(out[2 * 1200..].iter().all(|&v| v == 0.0), "no sample is left as it was");
    }

    #[test]
    fn a_render_with_nowhere_to_put_it_does_nothing() {
        let context = context(Arc::new(AudioJitterBuffer::new(1, 25.0)));
        let mut flags = AudioUnitRenderActionFlags(0);
        // SAFETY: as above.
        let mut time: AudioTimeStamp = unsafe { std::mem::zeroed() };
        let nowhere = AudioBuffer { mNumberChannels: 2, mDataByteSize: 0, mData: ptr::null_mut() };
        let mut list = AudioBufferList { mNumberBuffers: 1, mBuffers: [nowhere] };
        let (ref_con, flags, time) = (NonNull::from(&context).cast(), NonNull::from(&mut flags), NonNull::from(&mut time));
        for io_data in [ptr::null_mut(), &raw mut list] {
            assert_eq!(unsafe { render(ref_con, flags, time, 0, 256, io_data) }, 0);
        }
    }

    #[test]
    #[should_panic(expected = "mono")]
    fn only_a_mono_buffer_is_played() {
        let _ = AudioDeviceOutput::new(Arc::new(AudioJitterBuffer::new(2, 25.0)));
    }
}
