//! Watches the clipboard for two seconds with a `ClipboardSync` while the main run loop runs,
//! then stops and exits. It prints nothing unless something is copied on this Mac meanwhile
//! (and then only how much text it was, not the text). It only ever reads: nothing is put on
//! the clipboard.
//!
//!     cargo run -p remotemac-macos --example clipboard_probe [-- -v]
//!
//! It also checks that the watching is what it should be: a timer on the main run loop, due
//! every 0.4 s, there after `start` and gone after `stop` and after the `ClipboardSync` itself
//! is. With `-v` it says so on standard error; it fails (and says why) if any of that is not so.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use objc2_core_foundation::{CFAbsoluteTimeGetCurrent, CFRunLoop, CFRunLoopRunResult, kCFRunLoopDefaultMode};
use remotemac_macos::clipboard::ClipboardSync;
use remotemac_macos::util::is_main_thread;

/// How often a `ClipboardSync` looks at the clipboard, in seconds.
const POLL_INTERVAL: f64 = 0.4;

/// Run the main run loop (and with it the main dispatch queue) for so long.
fn run_main_loop(seconds: f64) {
    let until = Instant::now() + Duration::from_secs_f64(seconds);
    loop {
        let left = until.saturating_duration_since(Instant::now()).as_secs_f64();
        if left <= 0.0 {
            return;
        }
        // SAFETY: a constant of Core Foundation's, there for as long as the process is.
        let result = CFRunLoop::run_in_mode(unsafe { kCFRunLoopDefaultMode }, left, false);
        if result == CFRunLoopRunResult::Finished {
            // Nothing for the run loop to wait on: wait ourselves rather than spin.
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

/// In how many seconds the next timer on the main run loop is due, if there is one.
fn next_timer_due_in() -> Option<f64> {
    let main = CFRunLoop::main().expect("the main run loop");
    // SAFETY: a constant of Core Foundation's, there for as long as the process is.
    let at = main.next_timer_fire_date(unsafe { kCFRunLoopDefaultMode });
    (at != 0.0).then(|| at - CFAbsoluteTimeGetCurrent())
}

fn watching() -> bool {
    next_timer_due_in().is_some_and(|due| due <= POLL_INTERVAL + 0.1)
}

fn main() {
    let verbose = std::env::args().any(|arg| arg == "-v");
    let say = |what: String| {
        if verbose {
            eprintln!("{what}");
        }
    };
    assert!(is_main_thread());
    say(format!("before: next timer on the main run loop due in {:?}", next_timer_due_in()));
    assert!(!watching(), "something else has a timer on the main run loop: this probe cannot tell them apart");

    let sync = Arc::new(ClipboardSync::new());
    let copies = Arc::new(AtomicUsize::new(0));

    // From another thread, as a session does it: `start` takes itself to the main thread.
    {
        let sync = Arc::clone(&sync);
        let copies = Arc::clone(&copies);
        let start = move || {
            sync.start(move |text| {
                assert!(is_main_thread(), "a copy was reported off the main thread");
                copies.fetch_add(1, Ordering::Relaxed);
                println!("copied on this Mac: {} bytes of text", text.len());
            });
        };
        std::thread::spawn(start).join().expect("the thread that starts the watching");
    }
    assert!(!watching(), "`start` did its work before the main thread got to it");
    run_main_loop(0.05);
    say(format!("after start: next timer due in {:?}", next_timer_due_in()));
    assert!(watching(), "`start` left no timer on the main run loop");

    // Starting again replaces the timer; it does not add a second one.
    sync.start({
        let copies = Arc::clone(&copies);
        move |text| {
            assert!(is_main_thread(), "a copy was reported off the main thread");
            copies.fetch_add(1, Ordering::Relaxed);
            println!("copied on this Mac: {} bytes of text", text.len());
        }
    });

    run_main_loop(2.0);
    say(format!("after two seconds: next timer due in {:?}", next_timer_due_in()));
    assert!(watching(), "the timer did not go on repeating");

    {
        let sync = Arc::clone(&sync);
        std::thread::spawn(move || sync.stop()).join().expect("the thread that stops the watching");
    }
    run_main_loop(0.05);
    say(format!("after stop: next timer due in {:?}", next_timer_due_in()));
    assert!(!watching(), "`stop` left a timer on the main run loop");

    // A `ClipboardSync` that is dropped while watching stops too.
    sync.start(|_| {});
    run_main_loop(0.05);
    assert!(watching(), "`start` after `stop` left no timer on the main run loop");
    drop(sync);
    run_main_loop(0.05);
    say(format!("after drop: next timer due in {:?}", next_timer_due_in()));
    assert!(!watching(), "dropping the `ClipboardSync` left its timer on the main run loop");

    say(format!("copies seen: {}", copies.load(Ordering::Relaxed)));
}
