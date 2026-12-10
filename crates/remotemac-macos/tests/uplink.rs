//! What the viewer plays and records, as far as it can be tried on a Mac that has never been
//! asked for its microphone or camera: nothing here turns the microphone on, and the camera is
//! only started to see it refuse. (What can be tried without the engine or a device is in the
//! unit tests of `src/uplink.rs`.)
#![cfg(target_os = "macos")]

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use objc2_av_foundation::{AVAuthorizationStatus, AVCaptureDevice, AVMediaType, AVMediaTypeAudio, AVMediaTypeVideo};
use remotemac_macos::camera::VirtualCameraConstants;
use remotemac_macos::uplink::{CameraCapturer, ViewerAudio};

fn status(media: Option<&'static AVMediaType>) -> AVAuthorizationStatus {
    // SAFETY: a class method given AVFoundation's own constant. It reads what was decided and asks nothing.
    unsafe { AVCaptureDevice::authorizationStatusForMediaType(media.expect("a media type")) }
}

fn microphone_status() -> AVAuthorizationStatus {
    // SAFETY: AVFoundation's constant.
    status(unsafe { AVMediaTypeAudio })
}

fn camera_status() -> AVAuthorizationStatus {
    // SAFETY: AVFoundation's constant.
    status(unsafe { AVMediaTypeVideo })
}

#[test]
fn nothing_has_been_asked() {
    println!(
        "authorization: microphone {:?}, camera {:?} (0 not determined, 1 restricted, 2 denied, 3 authorized)",
        microphone_status(),
        camera_status()
    );
}

/// The one test that makes the engine run: a second and a bit of silence out of the default
/// output, with the microphone off throughout.
#[test]
fn plays_silence_and_rebuilds_when_the_configuration_changes() {
    let microphone = microphone_status();
    let packets = Arc::new(AtomicUsize::new(0));
    let states = Arc::new(AtomicUsize::new(0));
    let (packet, state) = (packets.clone(), states.clone());
    let audio = ViewerAudio::new(
        move |_, _| {
            packet.fetch_add(1, Ordering::Relaxed);
        },
        move |_| {
            state.fetch_add(1, Ordering::Relaxed);
        },
    );
    assert!(!audio.is_engine_running());
    assert_eq!(audio.rebuilds(), 0);

    // Wanting no microphone, as it was: nothing to do. Stopping what was not started: nothing either.
    audio.set_microphone(false, true);
    audio.stop();
    assert_eq!(audio.rebuilds(), 0);

    let began = Instant::now();
    audio.start();
    assert!(audio.is_engine_running(), "the engine did not start");
    println!("engine running {:.0} ms after start()", began.elapsed().as_secs_f64() * 1000.0);
    assert_eq!(audio.rebuilds(), 1);
    std::thread::sleep(Duration::from_millis(250));
    let first = audio.renders();
    println!("render block called {first} times in the first 250 ms");
    assert!(first > 0, "the render block is not being called");
    assert!(!audio.is_microphone_running());

    // Muted, it is still asked.
    audio.set_muted(true);
    std::thread::sleep(Duration::from_millis(100));
    assert!(audio.renders() > first);
    audio.set_muted(false);

    // The same microphone setting again: nothing. Another echo setting: a new engine (still without a microphone).
    audio.set_microphone(false, true);
    assert!(audio.is_engine_running());
    assert_eq!(audio.rebuilds(), 1);
    audio.set_microphone(false, false);
    assert!(audio.is_engine_running());
    assert_eq!(audio.rebuilds(), 2);
    assert!(!audio.is_microphone_running());

    // The device changed: a new engine 0.3 s later, and not before.
    audio.post_configuration_change();
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(audio.rebuilds(), 2, "rebuilt before the 0.3 s were over");
    std::thread::sleep(Duration::from_millis(300));
    assert!(audio.is_engine_running());
    assert_eq!(audio.rebuilds(), 3, "not rebuilt after a configuration change");
    let before = audio.renders();
    std::thread::sleep(Duration::from_millis(150));
    assert!(audio.renders() > before, "the new engine's render block is not being called");

    // A change just before the stop finds nothing playing when its 0.3 s are over.
    audio.post_configuration_change();
    let asked = Instant::now();
    audio.stop();
    println!("stop() took {:.1} ms", asked.elapsed().as_secs_f64() * 1000.0);
    let played = began.elapsed();
    assert!(!audio.is_engine_running());
    let stopped = audio.renders();
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(audio.renders(), stopped, "rendering after stop()");
    assert_eq!(audio.rebuilds(), 3, "rebuilt after stop()");
    assert!(!audio.is_engine_running());

    // The microphone was never on, nor asked for.
    assert!(!audio.is_microphone_running());
    assert_eq!((packets.load(Ordering::Relaxed), states.load(Ordering::Relaxed)), (0, 0));
    assert_eq!(microphone_status(), microphone);
    println!("{stopped} renders by {} engines; silence played for {:.2} s", audio.rebuilds(), played.as_secs_f64());
}

#[test]
fn lists_the_cameras() {
    let devices = CameraCapturer::available_devices();
    println!("{} camera(s):", devices.len());
    for device in &devices {
        println!("  {:?} ({})", device.name, device.id);
        assert!(!device.name.starts_with("RemoteMac"));
        assert_ne!(device.id, VirtualCameraConstants::DEVICE_UID);
    }
}

#[test]
fn the_camera_does_not_start_without_permission() {
    let camera = camera_status();
    if camera == AVAuthorizationStatus::Authorized {
        println!("skipped: the camera is authorized here, and this test must not turn it on");
        return;
    }
    let frames = Arc::new(AtomicBool::new(false));
    let seen = frames.clone();
    let capturer = CameraCapturer::new(move |_, _| seen.store(true, Ordering::Relaxed));
    assert!(!capturer.is_running());
    let (tx, rx) = mpsc::channel();
    let began = Instant::now();
    capturer.start(None, move |running| {
        let _ = tx.send((running, std::thread::current().id()));
    });
    let (running, thread) = rx.recv_timeout(Duration::from_secs(5)).expect("the completion to be called");
    println!("camera status {camera:?}: start reported {running} after {:.1} ms", began.elapsed().as_secs_f64() * 1000.0);
    assert!(!running);
    assert_ne!(thread, std::thread::current().id(), "the completion is for the camera's thread");
    assert!(!capturer.is_running());
    capturer.stop();
    // A second start, and one with a camera named, are refused the same way.
    let (tx, rx) = mpsc::channel();
    capturer.start(Some("no such camera"), move |running| {
        let _ = tx.send(running);
    });
    assert!(!rx.recv_timeout(Duration::from_secs(5)).expect("the completion to be called"));
    drop(capturer);
    std::thread::sleep(Duration::from_millis(50));
    assert!(!frames.load(Ordering::Relaxed));
    // Still not asked.
    assert_eq!(camera_status(), camera);
}
