//! The camera and microphone that apps on the host see, as far as they can be tried without
//! disturbing whoever is at this Mac, whether it has them installed or not: the questions that
//! only look, and the output unit playing silence into the default output device for a moment.
//!
//! Nothing here installs, removes, mutes or asks for anything, and the camera's sink is never
//! opened where there is a camera. Run with `--nocapture` to see what this Mac answers.

use std::path::Path;
use std::ptr::{self, NonNull};
use std::sync::Arc;
use std::thread::sleep;
use std::time::{Duration, Instant};

use objc2_core_audio::{
    AudioObjectGetPropertyData, AudioObjectPropertyAddress, kAudioDevicePropertyBufferFrameSize, kAudioDevicePropertyDeviceUID,
    kAudioHardwarePropertyDefaultOutputDevice, kAudioObjectPropertyElementMain, kAudioObjectPropertyScopeGlobal, kAudioObjectSystemObject,
};
use objc2_core_foundation::{CFRetained, CFString};
use objc2_core_video::{CVPixelBuffer, CVPixelBufferCreate, kCVPixelFormatType_32BGRA, kCVReturnSuccess};
use remotemac_core::{AudioJitterBuffer, AudioWire};
use remotemac_macos::PixelBuffer;
use remotemac_macos::camera::{CameraExtensionInstaller, ExtensionStatus, VirtualCameraConstants, VirtualCameraFeeder};
use remotemac_macos::mic::{AudioDeviceOutput, SpeakerMuter, VirtualMic};

/// One plain value of a Core Audio object's global scope.
fn audio_property<T: Copy>(object: u32, selector: u32, mut value: T) -> Option<T> {
    let mut address =
        AudioObjectPropertyAddress { mSelector: selector, mScope: kAudioObjectPropertyScopeGlobal, mElement: kAudioObjectPropertyElementMain };
    let mut size = size_of::<T>() as u32;
    let (address, size, data) = (NonNull::from(&mut address), NonNull::from(&mut size), NonNull::from(&mut value).cast());
    let status = unsafe { AudioObjectGetPropertyData(object, address, 0, ptr::null(), size, data) };
    (status == 0).then_some(value)
}

fn default_output_device() -> Option<u32> {
    audio_property(kAudioObjectSystemObject as u32, kAudioHardwarePropertyDefaultOutputDevice, 0u32).filter(|&id| id != 0)
}

fn device_uid(device: u32) -> Option<String> {
    let uid = audio_property::<*const CFString>(device, kAudioDevicePropertyDeviceUID, ptr::null())?;
    // The string comes with a reference that is ours to release.
    Some(unsafe { CFRetained::from_raw(NonNull::new(uid.cast_mut())?) }.to_string())
}

/// `milliseconds` of digital silence, in packets as the network delivers them.
fn push_silence(jitter: &AudioJitterBuffer, next_packet: &mut u32, milliseconds: usize) {
    let packet = [0.0f32; AudioWire::FRAMES_PER_PACKET];
    for _ in 0..milliseconds / 5 {
        jitter.push_f32(*next_packet, &packet);
        *next_packet += 1;
    }
}

#[test]
fn everything_can_be_shared_between_threads() {
    fn send_and_sync<T: Send + Sync>() {}
    send_and_sync::<VirtualCameraFeeder>();
    send_and_sync::<CameraExtensionInstaller>();
    send_and_sync::<ExtensionStatus>();
    send_and_sync::<VirtualMic>();
    send_and_sync::<SpeakerMuter>();
    send_and_sync::<AudioDeviceOutput>();
}

#[test]
fn the_camera_that_is_or_is_not_here() {
    let available = VirtualCameraFeeder::is_available();
    let in_use = VirtualCameraFeeder::is_in_use();
    println!("VirtualCameraFeeder::is_available() = {available}");
    println!("VirtualCameraFeeder::is_in_use() = {in_use}");
    println!("VirtualCameraConstants::extension_identifier() = {}", VirtualCameraConstants::extension_identifier());
    println!("CameraExtensionInstaller::is_bundled() = {}", CameraExtensionInstaller::is_bundled());

    // A test is not an app with an extension inside it.
    assert!(!CameraExtensionInstaller::is_bundled());
    // Made and dropped; nothing is asked of the system.
    drop(CameraExtensionInstaller::new(|status| println!("camera extension: {status:?}")));

    if available {
        // Opening the sink goes through the camera subsystem, which may ask for permission: not from a test.
        println!("the RemoteMac Camera is installed on this Mac: start() was not tried");
        return;
    }
    assert!(!in_use);
    let feeder = VirtualCameraFeeder::new();
    let started = feeder.start();
    println!("VirtualCameraFeeder::new().start() = {started}");
    assert!(!started);
    assert!(!feeder.start(), "and again");

    // Sending to a camera that was not opened, and closing it, do nothing.
    let mut buffer: *mut CVPixelBuffer = ptr::null_mut();
    assert_eq!(unsafe { CVPixelBufferCreate(None, 64, 64, kCVPixelFormatType_32BGRA, None, NonNull::from(&mut buffer)) }, kCVReturnSuccess);
    let frame = PixelBuffer::new(unsafe { CFRetained::from_raw(NonNull::new(buffer).expect("a pixel buffer")) });
    feeder.send(&frame);
    feeder.stop();
    VirtualCameraFeeder::default().stop();
}

#[test]
fn the_microphone_that_is_or_is_not_here() {
    let microphone = VirtualMic::device(VirtualMic::MICROPHONE_UID);
    let feed = VirtualMic::device(VirtualMic::FEED_UID);
    let available = VirtualMic::is_available();
    let on_disk = VirtualMic::is_installed_on_disk();
    let in_use = VirtualMic::is_in_use();
    let bundled = VirtualMic::bundled_driver_path();
    println!("VirtualMic::device(MICROPHONE_UID) = {microphone:?}");
    println!("VirtualMic::device(FEED_UID) = {feed:?}");
    println!("VirtualMic::is_available() = {available}");
    println!("VirtualMic::is_installed_on_disk() = {on_disk}");
    println!("VirtualMic::is_in_use() = {in_use}");
    println!("VirtualMic::bundled_driver_path() = {bundled:?}");

    assert_eq!(available, microphone.is_some() && feed.is_some());
    assert_eq!(on_disk, Path::new("/Library/Audio/Plug-Ins/HAL/RemoteMacAudio.driver").exists());
    if microphone.is_none() {
        assert!(!in_use);
    }
    // A test has no driver beside it.
    assert_eq!(bundled, None);
    assert_eq!(VirtualMic::device("no device has this UID"), None);
    assert_eq!(VirtualMic::device(""), None);

    // A device that is here is found by its UID.
    match default_output_device() {
        Some(device) => {
            let uid = device_uid(device).expect("the default output device's UID");
            println!("the default output device is {device}, UID {uid:?}; VirtualMic::device(that) = {:?}", VirtualMic::device(&uid));
            assert_eq!(VirtualMic::device(&uid), Some(device));
        }
        None => println!("this Mac has no output device: finding one by its UID was not tried"),
    }

    // Made and dropped; never asked to mute.
    drop(SpeakerMuter::new());
    drop(SpeakerMuter::default());
}

/// Start an output on `device`, see that its render callback takes what is in the jitter buffer, and
/// that stopping, starting again and dropping leave nothing running. All that is played is silence.
fn plays_silence_and_stops(device: u32, name: &str) {
    let jitter = Arc::new(AudioJitterBuffer::new(1, 25.0));
    let output = AudioDeviceOutput::new(jitter.clone());
    assert!(!output.is_running());
    // `start` asks the device for 256 frames a buffer, as the app does. What it was before, to tell of.
    let buffer_frames = || audio_property(device, kAudioDevicePropertyBufferFrameSize, 0u32);
    let frames_before = buffer_frames();
    let began = Instant::now();
    let started = output.start(device);
    println!("AudioDeviceOutput::start({name}, device {device}) = {started}");
    assert!(started);
    assert!(output.is_running());
    // Not every device takes 256, and the app does not mind when one does not: only told.
    println!("the device's buffer was {frames_before:?} frames before, and is {:?} while playing", buffer_frames());

    // Nothing buffered: the callback gets the jitter buffer's silence.
    sleep(Duration::from_millis(100));
    assert_eq!(jitter.stats().underruns, 0);

    // Zeros are silence too, but they only leave the buffer by being pulled, and the buffer only
    // counts an underrun when a pull finds it run dry.
    let mut packet = 0;
    push_silence(&jitter, &mut packet, 100);
    assert!(jitter.stats().buffered_ms > 90.0);
    let deadline = Instant::now() + Duration::from_millis(500);
    while jitter.stats().underruns == 0 && Instant::now() < deadline {
        sleep(Duration::from_millis(10));
    }
    let stats = jitter.stats();
    println!("after {:?} of playing: {stats:?}", began.elapsed());
    assert!(stats.underruns >= 1, "the render callback pulled the buffer dry: {stats:?}");
    assert!(stats.buffered_ms < 1.0, "{stats:?}");

    // Starting again stops what was playing first.
    assert!(output.start(device));
    assert!(output.is_running());
    output.stop();
    assert!(!output.is_running());
    println!("played silence for {:?} in all", began.elapsed());

    // Stopped: what arrives now stays where it is.
    push_silence(&jitter, &mut packet, 50);
    let waiting = jitter.stats().buffered_ms;
    sleep(Duration::from_millis(100));
    assert!(waiting > 40.0);
    assert_eq!(jitter.stats().buffered_ms, waiting);

    // Dropping one that is playing stops it.
    assert!(output.start(device));
    drop(output);
    let waiting = jitter.stats().buffered_ms;
    sleep(Duration::from_millis(50));
    assert_eq!(jitter.stats().buffered_ms, waiting);
    assert_eq!(Arc::strong_count(&jitter), 1, "nothing else holds the buffer");
    println!("the device's buffer is {:?} frames after stopping", buffer_frames());
}

#[test]
fn an_output_that_cannot_start_leaves_nothing_running() {
    let output = AudioDeviceOutput::new(Arc::new(AudioJitterBuffer::new(1, 25.0)));
    assert!(!output.is_running());
    output.stop(); // nothing to stop
    // No device has this id.
    assert!(!output.start(0x7fff_fff0));
    assert!(!output.is_running());
    output.stop();
}

#[test]
fn the_output_unit_starts_pulls_and_stops() {
    match default_output_device() {
        Some(device) => plays_silence_and_stops(device, "the default output device"),
        None => println!("this Mac has no output device: the output unit was not started"),
    }
}

/// The same into the driver's hidden feed device, which is where the app plays the viewer's
/// microphone. Not run unless asked for (`-- --ignored`): it uses the installed driver.
#[test]
#[ignore = "plays silence into the installed RemoteMac Mic Feed device"]
fn the_feed_device_takes_what_the_output_plays() {
    match VirtualMic::device(VirtualMic::FEED_UID) {
        Some(feed) => {
            plays_silence_and_stops(feed, "RemoteMac Mic Feed");
            println!("VirtualMic::is_in_use() afterwards = {}", VirtualMic::is_in_use());
        }
        None => println!("no RemoteMac audio driver on this Mac: the feed device was not tried"),
    }
}
