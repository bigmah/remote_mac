//! rmhost: share this Mac from the command line.
//!
//! ```text
//! rmhost [--port N] [--key KEY] [--name NAME] [--no-advertise] [--mute]
//!        [--no-input] [--no-clipboard | --clipboard-name NAME]
//!        [--no-devices | --stand-in-devices] [--stats] [--log FILE]
//!        [--test-pattern [WIDTHxHEIGHT]] [--hue 0…1]
//! ```
//!
//! `--log` keeps what it says in a file, which a viewer can then ask for.
//!
//! With no key given, the one the RemoteMac app uses on this Mac (made the first time it is
//! needed). `--test-pattern` shares a moving picture instead of the screen, for trying things
//! out: with `--no-input` nothing a viewer does reaches this Mac, and with `--no-devices` its
//! virtual camera and microphone are left alone. `--clipboard-name` has a pasteboard of that
//! name stand in for this Mac's clipboard, which is then left as it is.
//!
//! `--stand-in-devices` leaves them alone too, and has the viewer told there are both: what
//! an app here would do by opening one is typed (or piped) in instead, a line each: `camera
//! on`, `camera off`, `mic on`, `mic off`. What the viewer then sends is counted and said.

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("rmhost shares a Mac: it runs on macOS only");
    std::process::exit(1);
}

#[cfg(target_os = "macos")]
fn main() {
    macos::main();
}

#[cfg(target_os = "macos")]
mod macos {
    use std::sync::Arc;
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};

    use objc2::MainThreadMarker;
    use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy};
    use remotemac::macos::system;
    use remotemac::{AccessKey, Host, HostConfig, HostEvent, HostSource, StandInDevices};

    struct Options {
        config: HostConfig,
        stats: bool,
    }

    fn usage() -> ! {
        eprintln!(
            "usage: rmhost [--port N] [--key KEY] [--name NAME] [--no-advertise] [--mute] [--no-input] [--no-clipboard | --clipboard-name NAME] [--no-devices | --stand-in-devices] [--stats] [--log FILE] [--test-pattern [WIDTHxHEIGHT]] [--hue 0..1]"
        );
        std::process::exit(2);
    }

    fn options() -> Options {
        let mut args = std::env::args().skip(1).peekable();
        let (mut port, mut key, mut name) = (remotemac::core::DEFAULT_PORT, None::<String>, None::<String>);
        let (mut advertise, mut mute, mut input, mut clipboard, mut stats) = (true, false, true, true, false);
        let (mut devices, mut stand_ins) = (true, false);
        let (mut pattern, mut hue) = (None::<(usize, usize)>, 0.58f32);
        let mut clipboard_name = None::<String>;
        while let Some(arg) = args.next() {
            let mut value = |what: &str| args.next().unwrap_or_else(|| {
                eprintln!("{what} needs a value");
                usage()
            });
            match arg.as_str() {
                "--port" => port = value("--port").parse().unwrap_or_else(|_| usage()),
                "--key" => key = Some(value("--key")),
                "--name" => name = Some(value("--name")),
                "--hue" => hue = value("--hue").parse().unwrap_or_else(|_| usage()),
                "--no-advertise" => advertise = false,
                "--mute" => mute = true,
                "--no-input" => input = false,
                "--no-clipboard" => clipboard = false,
                "--clipboard-name" => clipboard_name = Some(value("--clipboard-name")),
                "--no-devices" => devices = false,
                "--stand-in-devices" => stand_ins = true,
                "--stats" => stats = true,
                "--log" => {
                    let path = value("--log");
                    if let Err(error) = remotemac::core::log::keep_in(path.as_ref()) {
                        eprintln!("could not keep a log in {path}: {error}");
                        std::process::exit(2);
                    }
                }
                "--test-pattern" => {
                    let size = args.next_if(|next| !next.starts_with("--"));
                    pattern = Some(match size {
                        Some(size) => {
                            let parsed = size.split_once(['x', 'X']).and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?)));
                            parsed.unwrap_or_else(|| usage())
                        }
                        None => (1920, 1080),
                    });
                }
                _ => usage(),
            }
        }
        let key = match key {
            Some(key) if AccessKey::is_valid(&key) => key,
            Some(_) => {
                eprintln!("that is not an access key (20 letters and digits, like ABCDE-FGHJK-LMNPQ-RSTUV)");
                std::process::exit(2);
            }
            None => system::HostKeyStore::standard().load_or_create(),
        };
        let mut config = HostConfig::new(key, name.unwrap_or_else(system::computer_name));
        config.port = port;
        config.advertise = advertise;
        config.mute_speakers = mute;
        config.inject_input = input;
        config.sync_clipboard = clipboard;
        config.clipboard_name = clipboard_name;
        config.uplink_devices = devices && !stand_ins;
        config.stand_in_devices = stand_ins.then(Arc::default);
        if let Some((width, height)) = pattern {
            config.source = HostSource::TestPattern { width, height, hue };
        }
        Options { config, stats }
    }

    /// Stop sharing before going, so that keys held down for the viewer are let go, the
    /// speakers come back and a display made for it is taken away.
    fn stop_on_signal(host: Arc<Host>) {
        // SAFETY: plain signal-mask calls with valid arguments. The mask is set before any other
        // thread exists, so every thread inherits it and only the one below takes these signals.
        unsafe {
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            libc::sigaddset(&mut set, libc::SIGINT);
            libc::sigaddset(&mut set, libc::SIGTERM);
            libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
            std::thread::spawn(move || {
                let mut signal = 0;
                libc::sigwait(&set, &mut signal);
                host.stop_and_settle(Duration::from_secs(1));
                std::process::exit(0);
            });
        }
    }

    /// With stand-ins for the camera and the microphone, what an app here would do by opening
    /// one is said on this program's input instead, a line each: `camera on`, `camera off`,
    /// `mic on`, `mic off`. What the viewer then sends, and how soon, is printed.
    fn stand_in_for_apps(devices: Arc<StandInDevices>) {
        std::thread::spawn(move || {
            for line in std::io::stdin().lines().map_while(Result::ok) {
                let (wanted, arrived, what) = match line.split_whitespace().next() {
                    Some("camera") => (&devices.camera_wanted, &devices.camera_frames, "camera"),
                    Some("mic") => (&devices.mic_wanted, &devices.mic_packets, "microphone"),
                    _ => continue,
                };
                let on = line.split_whitespace().nth(1) == Some("on");
                let (before, since) = (arrived.load(Ordering::Relaxed), Instant::now());
                wanted.store(on, Ordering::Relaxed);
                println!("an app here {} the {what}", if on { "opened" } else { "closed" });
                if !on {
                    continue;
                }
                // Not for long: the next line may be waiting.
                while since.elapsed() < Duration::from_secs(2) && arrived.load(Ordering::Relaxed) == before {
                    std::thread::sleep(Duration::from_millis(2));
                }
                match arrived.load(Ordering::Relaxed) == before {
                    true => println!("nothing of the viewer's {what} within two seconds"),
                    false => println!("the viewer's {what} arrived {:.0} ms after it was opened", since.elapsed().as_secs_f64() * 1000.0),
                }
            }
        });
    }

    pub fn main() {
        let Options { config, stats } = options();
        remotemac::core::log::set_mirror_to_stderr(true);
        let key = AccessKey::format(&config.access_key);
        let name = config.host_name.clone();
        let screen = config.source == HostSource::Screen;
        let stand_ins = config.stand_in_devices.clone();
        if let Some(devices) = stand_ins.clone() {
            stand_in_for_apps(devices);
        }

        let host = Arc::new(Host::new(move |event| match event {
            HostEvent::Listening { port } => println!("sharing \"{name}\" on port {port}  ·  access key {key}"),
            HostEvent::Stopped => println!("stopped"),
            HostEvent::Failed(why) => {
                eprintln!("could not share: {why}");
                std::process::exit(1);
            }
            HostEvent::PortTaken { port } => {
                eprintln!(
                    "could not share: port {port} is taken. Another program shares this Mac on it already (the RemoteMac app, if it's open), with its own access key: stop that one, or give this one another port with --port."
                );
                std::process::exit(1);
            }
            HostEvent::ClientConnected(who) => println!("{who} connected"),
            HostEvent::ClientDisconnected(why) => println!("viewer gone: {}", why.as_deref().unwrap_or("it left")),
        }));
        stop_on_signal(host.clone());

        if screen {
            if !system::screen_recording_allowed() {
                eprintln!("Screen Recording is not allowed for this program yet: allow it in System Settings → Privacy & Security, then start rmhost again.");
                system::request_screen_recording();
            }
            if config.inject_input && !system::accessibility_allowed() {
                eprintln!("Accessibility is not allowed for this program yet: a viewer will see the screen but not control it.");
            }
        }
        let acts_on_input = config.inject_input;
        host.start(config);

        if stats {
            let host = host.clone();
            let devices = stand_ins.clone();
            std::thread::spawn(move || {
                loop {
                    std::thread::sleep(Duration::from_secs(1));
                    // A line for each screen a viewer is being shown: the desktop's as it was
                    // before there were others, the rest with their numbers.
                    for (screen, s) in host.screen_stats() {
                        println!(
                            "{}{}x{}  {:.0} fps (captured {:.0}, lost {:.0})  {:.1} Mbps of {:.1}  encode {:.1} ms  rtt {:.1} ms  display {} Hz{}{}{}{}",
                            if screen == 0 { String::new() } else { format!("screen {screen}  ") },
                            s.width,
                            s.height,
                            s.fps,
                            s.captured_fps,
                            s.lost_fps,
                            s.bitrate_mbps,
                            s.target_mbps,
                            s.encode_ms,
                            s.rtt_ms,
                            s.display_hz,
                            if s.display_made_for_viewer { " (made to fit)" } else { "" },
                            match (&devices, s.camera_active) {
                                (Some(devices), true) => format!("  camera {} frames", devices.camera_frames.load(Ordering::Relaxed)),
                                (None, true) => "  camera".to_string(),
                                _ => String::new(),
                            },
                            if s.mic_active { format!("  mic {} packets, peak {:.2}", s.mic_packets, s.mic_peak) } else { String::new() },
                            if s.input.total() > 0 {
                                format!(
                                    "  input {} moves, {} buttons, {} scrolls, {} keys{}",
                                    s.input.moves,
                                    s.input.buttons,
                                    s.input.scrolls,
                                    s.input.keys,
                                    if acts_on_input { "" } else { " (none acted on)" },
                                )
                            } else {
                                String::new()
                            },
                        );
                    }
                }
            });
        }

        // The pointer's shape, the clipboard and the displays are the main thread's business,
        // and it needs a run loop to attend to them.
        let main = MainThreadMarker::new().expect("main() runs on the main thread");
        let app = NSApplication::sharedApplication(main);
        app.setActivationPolicy(NSApplicationActivationPolicy::Prohibited);
        app.run();
    }
}
