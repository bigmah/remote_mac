//! Says, for so many seconds, whenever an app opens or closes the RemoteMac Camera or the
//! RemoteMac Microphone on this Mac: the question a host asks to tell its viewer when to send
//! its own.
//!
//! `cargo run -p remotemac-macos --example devices_probe -- [SECONDS] [--feed FROM-TO]`
//!
//! Only looks, unless told to `--feed`: then the camera's sink is opened between those
//! seconds (with nothing sent to it), as a host's is while a viewer sends its camera, and the
//! question goes on being asked meanwhile, which closes the sink for a moment now and then.

use std::time::{Duration, Instant};

use remotemac_macos::camera::VirtualCameraFeeder;
use remotemac_macos::mic::VirtualMic;

fn main() {
    let mut seconds = 20.0;
    let mut feed: Option<(f64, f64)> = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--feed" => {
                let span = args.next().expect("--feed FROM-TO");
                let (from, to) = span.split_once('-').expect("--feed FROM-TO");
                feed = Some((from.parse().expect("seconds"), to.parse().expect("seconds")));
            }
            other => seconds = other.parse().expect("how many seconds"),
        }
    }
    println!("camera here: {}, microphone here: {}", VirtualCameraFeeder::is_available(), VirtualMic::is_available());
    let started = Instant::now();
    let feeder = VirtualCameraFeeder::new();
    let mut feeding = false;
    let mut last = None;
    while started.elapsed().as_secs_f64() < seconds {
        let at = started.elapsed().as_secs_f64();
        if let Some((from, to)) = feed {
            if !feeding && at >= from && at < to {
                feeding = true;
                println!("{at:6.2}  the sink opened: {}", feeder.start());
            } else if feeding && at >= to {
                feeding = false;
                feeder.stop();
                println!("{at:6.2}  the sink closed");
            }
        }
        let asked = Instant::now();
        let now = (feeder.is_wanted(), VirtualMic::is_in_use());
        let took = asked.elapsed().as_secs_f64() * 1000.0;
        if last != Some(now) {
            println!("{at:6.2}  camera open: {}, microphone open: {}", now.0, now.1);
            last = Some(now);
        }
        if took > 3.0 {
            println!("{at:6.2}  (asking took {took:.1} ms)");
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}
