//! What the display manager does on this Mac short of making a display: a viewer that asks for
//! the host's own display is given it, from a worker thread, while the main thread runs its run
//! loop as an app's does. Nothing is made, changed or removed.
//!
//! (A viewer that asks for a display of its own gets one — and that rearranges the screens of
//! whoever is at this Mac, so it is not something to run in passing.)

use std::process::ExitCode;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use objc2_core_foundation::{CFRunLoop, kCFRunLoopDefaultMode};
use remotemac_core::{RemoteDisplayChoice, VideoRequest};
use remotemac_macos::display::HostDisplayManager;

fn main() -> ExitCode {
    remotemac_core::log::set_mirror_to_stderr(true);
    println!("can make displays: {}", HostDisplayManager::is_available());
    println!("made for a viewer now: {}", HostDisplayManager::current_id());

    let (done, finished) = mpsc::channel();
    let worker = thread::spawn(move || {
        let manager = HostDisplayManager::shared();
        manager.set_sharing(true);

        // The host's own display, whatever the host has: the one choice that never makes one.
        let mut request = VideoRequest::new(2880, 1800);
        request.viewport_scale = 2;
        request.max_fps = 120;
        request.display = RemoteDisplayChoice::HostsOwn;
        let mut switches = 0;
        let began = Instant::now();
        let first = manager.prepare(&request, 1, &mut || switches += 1);
        println!(
            "session 1 is shown {first:?} (None: this Mac's own), after {:.1} ms",
            began.elapsed().as_secs_f64() * 1000.0
        );
        // The viewer's window changes size: the same again.
        request.viewport_width = 1920;
        request.viewport_height = 1200;
        let again = manager.prepare(&request, 1, &mut || switches += 1);
        // A second viewer arrives and the first leaves.
        let second = manager.prepare(&request, 2, &mut || switches += 1);
        manager.release(1);
        manager.release(2);
        manager.set_sharing(false);
        manager.set_sharing(true);

        let ok = first.is_none()
            && again.is_none()
            && second.is_none()
            && switches == 0
            && HostDisplayManager::current_id() == 0;
        let _ = done.send(ok);
    });

    // The main thread's run loop, until the worker is through.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut outcome = None;
    while outcome.is_none() && Instant::now() < deadline {
        // SAFETY: a constant of CoreFoundation's, there for as long as the framework is.
        CFRunLoop::run_in_mode(unsafe { kCFRunLoopDefaultMode }, 0.02, false);
        outcome = finished.try_recv().ok();
    }
    match outcome {
        Some(true) => {
            let _ = worker.join();
            println!("made for a viewer now: {}", HostDisplayManager::current_id());
            println!("ok");
            ExitCode::SUCCESS
        }
        Some(false) => {
            println!("FAILED: a session was shown something other than this Mac's own display");
            ExitCode::FAILURE
        }
        None => {
            println!("FAILED: the worker did not finish (is the main thread being reached?)");
            ExitCode::FAILURE
        }
    }
}
