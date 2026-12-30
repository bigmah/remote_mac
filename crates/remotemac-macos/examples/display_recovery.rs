//! The display manager with real displays: makes them, gets them into the states they have gone
//! wrong in, and checks that the desktop is where a viewer looks every time.
//!
//! It rearranges the screens of the Mac it runs on, so it is for one with no monitor, and says
//! no on any other unless told `--anyway`. It needs that Mac's logged-in session (its window
//! server), and no other program sharing the Mac with displays of its own.

use std::process::ExitCode;
use std::thread;
use std::time::Duration;

use objc2::MainThreadMarker;
use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy};
use objc2_core_graphics::{CGDisplayBounds, CGDisplayIsBuiltin, CGError, CGGetOnlineDisplayList, CGMainDisplayID};
use remotemac_core::{RemoteDisplayChoice, VideoRequest};
use remotemac_macos::display::HostDisplayManager;

fn request(display: RemoteDisplayChoice) -> VideoRequest {
    let mut request = VideoRequest::new(2880, 1800);
    request.viewport_scale = 2;
    request.max_fps = 120;
    request.display = display;
    request
}

/// (`CGDisplayIsOnline` goes on saying yes of a display that this program made and let go of.)
fn is_there(id: u32) -> bool {
    let mut ids = [0u32; 32];
    let mut count = 0;
    // SAFETY: `ids` has room for as many as it is said to have, and `count` is a place for a number.
    let listed = unsafe { CGGetOnlineDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut count) };
    listed == CGError::Success && ids[..count as usize].contains(&id)
}

fn left_edge(id: u32) -> i32 {
    CGDisplayBounds(id).origin.x as i32
}

/// Whether `desktop` is the main display and `extra` is past its right edge.
fn in_order(desktop: Option<u32>, extra: Option<u32>) -> bool {
    let Some(desktop) = desktop else { return false };
    let wide = CGDisplayBounds(desktop).size.width as i32;
    CGMainDisplayID() == desktop && extra.is_none_or(|extra| is_there(extra) && left_edge(extra) >= wide)
}

fn checks() -> bool {
    let manager = HostDisplayManager::shared();
    let mut all_well = true;
    let mut check = |what: &str, well: bool| {
        println!("{} {what} (main display {})", if well { "ok     " } else { "FAILED " }, CGMainDisplayID());
        all_well &= well;
    };
    let matched = request(RemoteDisplayChoice::Matched);
    let own = request(RemoteDisplayChoice::HostsOwn);

    let desktop = manager.prepare(&matched, 1, &mut || {});
    check("a desktop is made and is the main display", in_order(desktop, None));
    let extra = manager.prepare_extra(1, None, 2);
    check("a screen beside it leaves it the main display", extra.is_some() && in_order(desktop, extra));

    // How a Mac was left showing its viewers an empty desktop: the desktop goes, the screen
    // beside it is all there is and takes its place, and a desktop is made again.
    let shown = manager.prepare(&own, 1, &mut || {});
    check("with the desktop gone, the screen is the main display", shown.is_none() && Some(CGMainDisplayID()) == extra);
    let desktop = manager.prepare(&matched, 1, &mut || {});
    check("a desktop made after the screen takes its place back", in_order(desktop, extra));

    let gone = manager.remove_extra(1);
    check("a screen that is removed is gone", gone && extra.is_none_or(|extra| !is_there(extra)) && manager.extra_id(1) == 0);
    check("and leaves the desktop as it was", in_order(desktop, None));
    check("one that isn't there isn't removed", !manager.remove_extra(1));

    manager.release(1);
    manager.reset();
    check("starting over leaves nothing made", HostDisplayManager::current_id() == 0 && desktop.is_none_or(|desktop| !is_there(desktop)));

    // An app that shows a Mac's desktop and two of its screens connects to all three at once.
    for round in 1..=5u64 {
        let (first, second, third) = (round * 10, round * 10 + 1, round * 10 + 2);
        let desktop = thread::spawn(move || HostDisplayManager::shared().prepare(&request(RemoteDisplayChoice::Matched), first, &mut || {}));
        let one = thread::spawn(move || HostDisplayManager::shared().prepare_extra(1, None, second));
        let two = thread::spawn(move || HostDisplayManager::shared().prepare_extra(2, None, third));
        let (desktop, one, two) = (desktop.join().unwrap(), one.join().unwrap(), two.join().unwrap());
        let apart = matches!((one, two), (Some(one), Some(two)) if left_edge(two) >= left_edge(one) + CGDisplayBounds(one).size.width as i32);
        check(&format!("three that arrive together, round {round}"), in_order(desktop, one) && in_order(desktop, two) && apart);
        manager.reset();
    }
    check("nothing is wrong at the end", manager.trouble().is_none());
    all_well
}

fn main() -> ExitCode {
    remotemac_core::log::set_mirror_to_stderr(true);
    if CGDisplayIsBuiltin(CGMainDisplayID()) && !std::env::args().any(|arg| arg == "--anyway") {
        eprintln!("this Mac has a screen, which this would rearrange: run it on one with no monitor, or with --anyway");
        return ExitCode::from(2);
    }
    // As an app has it: a program without this is not told of displays that come and go, and
    // goes on seeing them as they were when it started.
    let main = MainThreadMarker::new().expect("main() runs on the main thread");
    let app = NSApplication::sharedApplication(main);
    app.setActivationPolicy(NSApplicationActivationPolicy::Prohibited);
    thread::spawn(|| {
        thread::sleep(Duration::from_secs(180));
        println!("FAILED: not finished in three minutes");
        std::process::exit(1);
    });
    thread::spawn(|| {
        let well = std::panic::catch_unwind(checks).unwrap_or(false);
        println!("{}", if well { "ok" } else { "FAILED" });
        std::process::exit(i32::from(!well));
    });
    app.run();
    ExitCode::SUCCESS
}
