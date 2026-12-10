//! Watches the pointer's shape for about two seconds and prints what the monitor reports.
//! No window, no dock icon: only the main run loop, which the monitor's timer needs.
//!
//! `cargo run -p remotemac-macos --example cursor_probe`

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use objc2_foundation::{NSDate, NSRunLoop};
use remotemac_macos::cursor::CursorMonitor;
use remotemac_macos::util::is_main_thread;

fn run_main_loop(seconds: f64) {
    NSRunLoop::mainRunLoop().runUntilDate(&NSDate::dateWithTimeIntervalSinceNow(seconds));
}

fn main() {
    // SAFETY: looks a name up in what the process has loaded.
    let seed = unsafe { libc::dlsym(libc::dlopen(std::ptr::null(), libc::RTLD_NOW), c"CGSCurrentCursorSeed".as_ptr()) };
    println!(
        "CGSCurrentCursorSeed: {}",
        if seed.is_null() { "not found (polling 15×/s)" } else { "found (polling 60×/s)" }
    );
    println!("supported: {}", CursorMonitor::is_supported());

    let monitor = Arc::new(CursorMonitor::new());
    let shapes = Arc::new(AtomicUsize::new(0));
    let off_main = Arc::new(AtomicUsize::new(0));

    // Started from another thread, as a session would.
    let starter = {
        let (monitor, shapes, off_main) = (monitor.clone(), shapes.clone(), off_main.clone());
        std::thread::spawn(move || {
            monitor.start(move |shape| {
                shapes.fetch_add(1, Ordering::Relaxed);
                if !is_main_thread() {
                    off_main.fetch_add(1, Ordering::Relaxed);
                }
                // A shape that was reported before comes without its picture: the viewer has it.
                let picture = if shape.png.is_empty() {
                    "no PNG (reported before)".to_string()
                } else if shape.png.starts_with(b"\x89PNG\r\n\x1a\n") {
                    format!("PNG {} bytes", shape.png.len())
                } else {
                    format!("{} bytes that are not a PNG", shape.png.len())
                };
                println!(
                    "shape {:016x}: {} × {} points, hot spot ({}, {}), {picture}",
                    shape.id, shape.width, shape.height, shape.hot_x, shape.hot_y,
                );
            });
        })
    };
    starter.join().expect("the starting thread");
    run_main_loop(2.0);
    let while_running = shapes.load(Ordering::Relaxed);

    // Started again: the shape is reported anew, with its picture.
    monitor.start({
        let shapes = shapes.clone();
        move |shape| {
            shapes.fetch_add(1, Ordering::Relaxed);
            println!("after a restart, shape {:016x}: PNG {} bytes", shape.id, shape.png.len());
        }
    });
    run_main_loop(0.2);
    let after_restart = shapes.load(Ordering::Relaxed);

    // Stopped from another thread: nothing after.
    let stopper = {
        let monitor = monitor.clone();
        std::thread::spawn(move || monitor.stop())
    };
    stopper.join().expect("the stopping thread");
    run_main_loop(0.3);
    let after_stop = shapes.load(Ordering::Relaxed);
    run_main_loop(0.3);

    println!(
        "{while_running} shape(s) in two seconds, {} more after a restart, {} after stopping, {} off the main thread",
        after_restart - while_running,
        shapes.load(Ordering::Relaxed) - after_stop,
        off_main.load(Ordering::Relaxed),
    );
}
