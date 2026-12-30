//! rmgrid: several Macs in one window, as the app that embeds the viewer would show them.
//!
//! ```text
//! rmgrid [options] HOST[:PORT][#SCREEN]=KEY …
//! ```
//!
//! Each Mac is a tile; click one to open it up and work on it, ⌃⌥⎋ to make it a tile again.
//! `#SCREEN` is one of a Mac's screens beside its desktop (1 and up), a tile of its own:
//! `mini.local=KEY mini.local#1=KEY` is its desktop and the first screen beside it.
//!
//! Options, mostly for trying things from a script:
//! - `--size WIDTHxHEIGHT`   the window's content size in points (default 1200x760)
//! - `--no-activate`         don't come to the front or take the keyboard
//! - `--view-only`           watch without controlling
//! - `--no-clipboard`        keep this Mac's clipboard and theirs apart
//! - `--clipboard-name NAME` a pasteboard of that name in place of this Mac's clipboard, which
//!   is then left as it is
//! - `--no-sound`            the Mac that's opened up isn't heard here (for one showing this
//!   very Mac, whose sound would come round again)
//! - `--stand-in-devices`    a drawn picture and a tone in place of this Mac's camera and
//!   microphone, which are then never switched on or asked for
//! - `--camera MODE`, `--mic MODE`   `auto` (while an app on that Mac uses it: the default),
//!   `on` or `off`, for every Mac
//! - `--camera-device NAME`  which of this Mac's cameras is sent, by its name or a part of it
//!   (default: the system's)
//! - `--expand N@SECONDS`    open tile N (from 0) so many seconds in
//! - `--collapse@SECONDS`    make it a tile again
//! - `--hide@SECONDS`, `--show@SECONDS`   as the app does when the page with the tiles is not shown
//! - `--remove SCREEN@SECONDS`   ask the first Mac to take that screen beside its desktop away
//! - `--reset@SECONDS`       ask it to start over with all of its screens
//! - `--log@SECONDS`         ask it for its log
//! - `--seconds N`           quit after so long (exit status 1 unless every Mac came to life)
//! - `--test-input N@SECONDS`   with tile N open and its Mac sharing this Mac's main display: send
//!   a pointer move to where the pointer already is (it must not move) and tap F19, which is
//!   bound to nothing (the system must see it go down and come up)

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("rmgrid shows Macs on a Mac: it runs on macOS only");
    std::process::exit(1);
}

#[cfg(target_os = "macos")]
fn main() {
    macos::main();
}

#[cfg(target_os = "macos")]
mod macos {
    use std::cell::{Cell, RefCell};
    use std::ffi::c_void;
    use std::ptr::NonNull;
    use std::rc::Rc;

    use block2::RcBlock;
    use objc2::rc::Retained;
    use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send};
    use objc2_app_kit::{
        NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSColor, NSEvent, NSScreen, NSView, NSWindow, NSWindowStyleMask,
    };
    use objc2_foundation::{NSPoint, NSRect, NSSize, NSString, NSTimer};
    use remotemac::core::Clock;
    use remotemac::core::ScreensAsk;
    use remotemac::{Event, Events, Mode, Rect, SessionId, State, Target, Uplink, Viewer};

    struct Tile {
        id: SessionId,
        name: String,
        lived: Cell<bool>,
    }

    /// The window's contents: what the clicks and the resizes are told to.
    struct Grid {
        viewer: Viewer,
        tiles: Vec<Tile>,
        expanded: Cell<Option<usize>>,
        size: Cell<(f64, f64)>,
        shown: Cell<bool>,
    }

    impl Grid {
        /// Where tile `index` goes among `count`, in a content area this size: a grid as near
        /// square as it comes, each tile 16:10 inside its cell.
        fn tile_rect(index: usize, count: usize, (width, height): (f64, f64)) -> Rect {
            let columns = (count as f64).sqrt().ceil().max(1.0) as usize;
            let rows = count.div_ceil(columns).max(1);
            let gap = 14.0;
            let (cell_w, cell_h) = ((width - gap) / columns as f64, (height - gap) / rows as f64);
            let (room_w, room_h) = (cell_w - gap, cell_h - gap);
            let tile_w = room_w.min(room_h * 1.6).max(32.0);
            let tile_h = (tile_w / 1.6).max(20.0);
            let (column, row) = (index % columns, index / columns);
            Rect::new(
                (gap + column as f64 * cell_w + (room_w - tile_w) / 2.0).round(),
                (gap + row as f64 * cell_h + (room_h - tile_h) / 2.0).round(),
                tile_w.round(),
                tile_h.round(),
            )
        }

        fn layout(&self) {
            let size = self.size.get();
            match self.expanded.get() {
                Some(open) => {
                    for (index, tile) in self.tiles.iter().enumerate() {
                        if index == open {
                            self.viewer.place(tile.id, Rect::new(0.0, 0.0, size.0, size.1));
                        } else {
                            self.viewer.hide(tile.id);
                        }
                    }
                }
                None => {
                    for (index, tile) in self.tiles.iter().enumerate() {
                        self.viewer.place(tile.id, Self::tile_rect(index, self.tiles.len(), size));
                    }
                }
            }
        }

        fn expand(&self, index: usize) {
            let Some(tile) = self.tiles.get(index) else { return };
            println!("[{}] opening up", tile.name);
            self.expanded.set(Some(index));
            self.viewer.set_mode(tile.id, Mode::Expanded);
            self.layout();
        }

        fn collapse(&self) {
            let Some(open) = self.expanded.take() else { return };
            println!("[{}] back to a tile", self.tiles[open].name);
            self.viewer.set_mode(self.tiles[open].id, Mode::Tile);
            self.layout();
        }

        /// A click that went through the stage: on a tile, or on nothing.
        fn clicked(&self, at: NSPoint) {
            if self.expanded.get().is_some() {
                return;
            }
            let hit = (0..self.tiles.len()).find(|&index| {
                let rect = Self::tile_rect(index, self.tiles.len(), self.size.get());
                at.x >= rect.x && at.x < rect.x + rect.width && at.y >= rect.y && at.y < rect.y + rect.height
            });
            if let Some(index) = hit {
                self.expand(index);
            }
        }

        fn name(&self, id: SessionId) -> &str {
            self.tiles.iter().find(|tile| tile.id == id).map(|tile| tile.name.as_str()).unwrap_or("?")
        }

        fn heard(&self, id: SessionId, event: Event) {
            let name = self.name(id);
            match event {
                Event::State(state) => {
                    if state == State::Live
                        && let Some(tile) = self.tiles.iter().find(|tile| tile.id == id)
                    {
                        tile.lived.set(true);
                    }
                    println!("[{name}] {state:?}");
                }
                Event::Host { name: host, has_camera, has_microphone, extra_screens, takes_asks } => {
                    println!("[{name}] is \"{host}\" (camera {has_camera}, microphone {has_microphone}, {extra_screens} screens beside its desktop, can be asked about them {takes_asks})")
                }
                Event::StreamSize { width, height, display_width, display_height } => {
                    println!("[{name}] stream {width}x{height}, display {display_width}x{display_height} pt")
                }
                Event::DeviceDemand { camera, mic } => println!("[{name}] wants camera {camera}, microphone {mic}"),
                Event::Uplink { camera, mic } => println!("[{name}] sending camera {camera}, microphone {mic}"),
                Event::Stats(s) => {
                    let host = s
                        .host
                        .map(|h| format!("  host: changed {:.0}/s sent {:.0} lost {:.0} encode {:.1} ms", h.captured_fps, h.sent_fps, h.lost_fps, h.encode_ms))
                        .unwrap_or_default();
                    println!(
                        "[{name}] {}x{} @{} on glass {:.0} fps (received {:.0}, skipped {}, hitches {}, glass {:.0} Hz) latency {:.1} ms (p95 {:.1}) spacing p95 {:.1} ms max {:.1} ms waited {:.1} ms decode {:.1} ms {:.2} Mbps rtt {:.2} ms repaired {} keyreq {} audio {}{}{host}",
                        s.width,
                        s.height,
                        s.stream_fps,
                        s.fps,
                        s.received_fps,
                        s.skipped,
                        s.hitches,
                        s.display_hz,
                        s.latency_ms,
                        s.latency_p95_ms,
                        s.frame_interval_p95_ms,
                        s.frame_interval_max_ms,
                        s.playout_delay_ms,
                        s.decode_ms,
                        s.bitrate_mbps,
                        s.rtt_ms,
                        s.lost_packets,
                        s.keyframe_requests,
                        s.audio_packets,
                        if s.display_made_for_viewer { "  display made to fit" } else { "" },
                    );
                }
                Event::Trouble(why) => {
                    if let Some(why) = why {
                        println!("[{name}] trouble: {why}");
                    }
                }
                Event::Log(text) => println!("[{name}] its log, {} lines:\n{text}", text.lines().count()),
                Event::MinimizeRequested => self.collapse(),
            }
        }
    }

    struct GridIvars {
        grid: RefCell<Option<Rc<Grid>>>,
    }

    define_class!(
        // SAFETY: NSView has no subclassing requirements beyond being used on the main thread,
        // and `GridView` does not implement `Drop`.
        #[unsafe(super(NSView))]
        #[thread_kind = MainThreadOnly]
        #[name = "RMGridView"]
        #[ivars = GridIvars]
        struct GridView;

        impl GridView {
            /// Top-left origin, as a page laid out in the window would have it.
            #[unsafe(method(isFlipped))]
            fn is_flipped(&self) -> bool {
                true
            }

            #[unsafe(method(mouseDown:))]
            fn mouse_down(&self, event: &NSEvent) {
                let at = self.convertPoint_fromView(event.locationInWindow(), None);
                let grid = self.ivars().grid.borrow().clone();
                if let Some(grid) = grid {
                    grid.clicked(at);
                }
            }

            #[unsafe(method(setFrameSize:))]
            fn set_frame_size(&self, size: NSSize) {
                // SAFETY: the superclass's method, with the argument it takes.
                let _: () = unsafe { msg_send![super(self), setFrameSize: size] };
                let grid = self.ivars().grid.borrow().clone();
                if let Some(grid) = grid {
                    grid.size.set((size.width, size.height));
                    grid.layout();
                }
            }
        }
    );

    impl GridView {
        fn new(main: MainThreadMarker, frame: NSRect) -> Retained<Self> {
            let this = Self::alloc(main).set_ivars(GridIvars { grid: RefCell::new(None) });
            // SAFETY: NSView's designated initialiser.
            unsafe { msg_send![super(this), initWithFrame: frame] }
        }
    }

    #[derive(Default)]
    struct Script {
        expand: Option<(usize, f64)>,
        collapse: Option<f64>,
        hide: Option<f64>,
        show: Option<f64>,
        test_input: Option<(usize, f64)>,
        /// What to ask the first Mac, and when.
        asks: Vec<(ScreensAsk, f64)>,
        seconds: Option<f64>,
    }

    /// Where the input test has got to: what to do next, and when.
    #[derive(Clone, Copy)]
    enum InputTest {
        Start,
        SentMove { before: (f64, f64) },
        SentKeyDown { moved: bool },
        SentKeyUp { moved: bool, down: bool },
    }

    const F19: u16 = 80;

    fn pointer_now() -> (f64, f64) {
        let at = objc2_core_graphics::CGEvent::location(objc2_core_graphics::CGEvent::new(None).as_deref());
        (at.x, at.y)
    }

    fn f19_is_down() -> bool {
        objc2_core_graphics::CGEventSource::key_state(objc2_core_graphics::CGEventSourceStateID::CombinedSessionState, F19)
    }

    /// One step of the input test for the session `id`. `None` when it is over.
    fn input_test_step(viewer: &Viewer, id: SessionId, step: InputTest) -> Option<InputTest> {
        use remotemac::core::InputEvent;
        match step {
            InputTest::Start => {
                let before = pointer_now();
                let display = objc2_core_graphics::CGDisplayBounds(objc2_core_graphics::CGMainDisplayID());
                let x = ((before.0 - display.origin.x) / display.size.width).clamp(0.0, 1.0) as f32;
                let y = ((before.1 - display.origin.y) / display.size.height).clamp(0.0, 1.0) as f32;
                viewer.send_input(id, InputEvent::MouseMove { x, y, dx: 0.0, dy: 0.0 });
                Some(InputTest::SentMove { before })
            }
            InputTest::SentMove { before } => {
                let after = pointer_now();
                let moved = (after.0 - before.0).abs() > 2.0 || (after.1 - before.1).abs() > 2.0;
                viewer.send_input(id, InputEvent::Key { code: F19, down: true, is_repeat: false, modifiers: 0 });
                Some(InputTest::SentKeyDown { moved })
            }
            InputTest::SentKeyDown { moved } => {
                let down = f19_is_down();
                viewer.send_input(id, InputEvent::Key { code: F19, down: false, is_repeat: false, modifiers: 0 });
                Some(InputTest::SentKeyUp { moved, down })
            }
            InputTest::SentKeyUp { moved, down } => {
                let up = !f19_is_down();
                let say = |ok: bool| if ok { "ok" } else { "FAILED" };
                println!("input test: pointer stayed put {}, key down {}, key up {}", say(!moved), say(down), say(up));
                None
            }
        }
    }

    struct Options {
        /// Each with the screen of it asked for (0: its desktop) and its access key.
        targets: Vec<(Target, u8, String)>,
        size: (f64, f64),
        activate: bool,
        view_only: bool,
        clipboard: bool,
        sound: bool,
        stand_ins: bool,
        camera: Uplink,
        mic: Uplink,
        camera_device: Option<String>,
        clipboard_name: Option<String>,
        script: Script,
    }

    fn usage() -> ! {
        eprintln!(
            "usage: rmgrid [--size WxH] [--no-activate] [--view-only] [--no-clipboard | --clipboard-name NAME] [--no-sound] [--stand-in-devices] [--camera auto|on|off] [--mic auto|on|off] [--camera-device NAME] [--expand N@SECONDS] [--collapse@SECONDS] [--hide@SECONDS] [--show@SECONDS] [--test-input N@SECONDS] [--remove SCREEN@SECONDS] [--reset@SECONDS] [--log@SECONDS] [--seconds N] HOST[:PORT][#SCREEN]=KEY …"
        );
        std::process::exit(2);
    }

    fn options() -> Options {
        let mut options = Options { targets: Vec::new(), size: (1200.0, 760.0), activate: true, view_only: false, clipboard: true, sound: true, stand_ins: false, camera: Uplink::Auto, mic: Uplink::Auto, camera_device: None, clipboard_name: None, script: Script::default() };
        let mut args = std::env::args().skip(1);
        let at = |text: &str| -> Option<(usize, f64)> {
            let (index, seconds) = text.split_once('@')?;
            Some((index.parse().ok()?, seconds.parse().ok()?))
        };
        let mode = |text: String| match text.as_str() {
            "auto" => Uplink::Auto,
            "on" => Uplink::On,
            "off" => Uplink::Off,
            _ => usage(),
        };
        while let Some(arg) = args.next() {
            let mut value = || args.next().unwrap_or_else(|| usage());
            if let Some(seconds) = arg.strip_prefix("--collapse@") {
                options.script.collapse = Some(seconds.parse().unwrap_or_else(|_| usage()));
            } else if let Some(seconds) = arg.strip_prefix("--reset@") {
                options.script.asks.push((ScreensAsk::Reset, seconds.parse().unwrap_or_else(|_| usage())));
            } else if let Some(seconds) = arg.strip_prefix("--log@") {
                options.script.asks.push((ScreensAsk::Log, seconds.parse().unwrap_or_else(|_| usage())));
            } else if let Some(seconds) = arg.strip_prefix("--hide@") {
                options.script.hide = Some(seconds.parse().unwrap_or_else(|_| usage()));
            } else if let Some(seconds) = arg.strip_prefix("--show@") {
                options.script.show = Some(seconds.parse().unwrap_or_else(|_| usage()));
            } else {
                match arg.as_str() {
                    "--no-activate" => options.activate = false,
                    "--view-only" => options.view_only = true,
                    "--no-clipboard" => options.clipboard = false,
                    "--no-sound" => options.sound = false,
                    "--clipboard-name" => options.clipboard_name = Some(value()),
                    "--stand-in-devices" => options.stand_ins = true,
                    "--camera" => options.camera = mode(value()),
                    "--mic" => options.mic = mode(value()),
                    "--camera-device" => options.camera_device = Some(value()),
                    "--seconds" => options.script.seconds = Some(value().parse().unwrap_or_else(|_| usage())),
                    "--expand" => options.script.expand = Some(at(&value()).unwrap_or_else(|| usage())),
                    "--remove" => {
                        let (screen, seconds) = at(&value()).unwrap_or_else(|| usage());
                        options.script.asks.push((ScreensAsk::Remove(screen as u8), seconds));
                    }
                    "--test-input" => options.script.test_input = Some(at(&value()).unwrap_or_else(|| usage())),
                    "--size" => {
                        let size = value();
                        let parsed = size.split_once(['x', 'X']).and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?)));
                        options.size = parsed.unwrap_or_else(|| usage());
                    }
                    other if !other.starts_with("--") => match other.rsplit_once('=') {
                        Some((target, key)) if remotemac::AccessKey::is_valid(key) => {
                            let (target, screen) = match target.rsplit_once('#') {
                                Some((target, screen)) => (target, screen.parse().unwrap_or_else(|_| usage())),
                                None => (target, 0),
                            };
                            options.targets.push((Target::parse(target), screen, key.to_string()))
                        }
                        _ => usage(),
                    },
                    _ => usage(),
                }
            }
        }
        if options.targets.is_empty() {
            usage();
        }
        options
    }

    pub fn main() {
        let options = options();
        remotemac::core::log::set_mirror_to_stderr(true);
        let main = MainThreadMarker::new().expect("main() runs on the main thread");
        let app = NSApplication::sharedApplication(main);
        app.setActivationPolicy(if options.activate { NSApplicationActivationPolicy::Regular } else { NSApplicationActivationPolicy::Accessory });

        let frame = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(options.size.0, options.size.1));
        let style = NSWindowStyleMask::Titled | NSWindowStyleMask::Closable | NSWindowStyleMask::Miniaturizable | NSWindowStyleMask::Resizable;
        // SAFETY: NSWindow's designated initialiser, on the main thread.
        let window = unsafe { NSWindow::initWithContentRect_styleMask_backing_defer(NSWindow::alloc(main), frame, style, NSBackingStoreType::Buffered, false) };
        // SAFETY: the window is ours to keep; it must not release itself when closed.
        unsafe { window.setReleasedWhenClosed(false) };
        window.setTitle(&NSString::from_str("rmgrid"));
        window.setBackgroundColor(Some(&NSColor::colorWithSRGBRed_green_blue_alpha(0.09, 0.094, 0.114, 1.0)));
        let view = GridView::new(main, frame);
        window.setContentView(Some(&view));
        if options.activate {
            window.center();
        } else if let Some(screen) = NSScreen::mainScreen(main) {
            // Out of the way of whoever is working: the bottom-right corner.
            let visible = screen.visibleFrame();
            window.setFrameOrigin(NSPoint::new(visible.origin.x + visible.size.width - options.size.0 - 8.0, visible.origin.y + 8.0));
        }

        // SAFETY: a valid window that lives as long as the viewer (both until the process
        // ends), on the main thread.
        let viewer = unsafe { Viewer::new(Retained::as_ptr(&window) as *mut c_void) };
        let mut settings = viewer.settings();
        settings.view_only = options.view_only;
        settings.sync_clipboard = options.clipboard;
        settings.play_audio = options.sound;
        settings.clipboard_name = options.clipboard_name.clone();
        settings.stand_in_devices = options.stand_ins;
        if let Some(wanted) = &options.camera_device {
            let Some(camera) = Viewer::cameras().into_iter().find(|camera| camera.name.contains(wanted.as_str()) || camera.id == *wanted) else {
                eprintln!("rmgrid: no camera here is called \"{wanted}\"");
                std::process::exit(2);
            };
            println!("camera: {}", camera.name);
            settings.camera_device_id = Some(camera.id);
        }
        viewer.set_settings(settings);
        let events: RefCell<Events> = RefCell::new(viewer.events().expect("the viewer's events, asked for once"));
        let tiles = options
            .targets
            .iter()
            .map(|(target, screen, key)| {
                let name = match target {
                    Target::Address { host, port } => format!("{host}:{port}"),
                    Target::Found(found) => found.name.clone(),
                };
                let name = if *screen == 0 { name } else { format!("{name}#{screen}") };
                let id = viewer.connect_screen(target.clone(), key, *screen);
                viewer.set_uplink(id, options.camera, options.mic);
                Tile { id, name, lived: Cell::new(false) }
            })
            .collect::<Vec<_>>();
        let grid = Rc::new(Grid { viewer, tiles, expanded: Cell::new(None), size: Cell::new(options.size), shown: Cell::new(true) });
        *view.ivars().grid.borrow_mut() = Some(grid.clone());
        grid.layout();

        if options.activate {
            window.makeKeyAndOrderFront(None);
            #[allow(deprecated)]
            app.activateIgnoringOtherApps(true);
        } else {
            window.orderFrontRegardless();
        }
        println!("rmgrid window {}", window.windowNumber());

        let started = Clock::now();
        let script = RefCell::new(options.script);
        let input_test: Cell<Option<(SessionId, InputTest, f64)>> = Cell::new(None);
        let quit_with = window.clone();
        let tick = RcBlock::new(move |_timer: NonNull<NSTimer>| {
            loop {
                let next = events.borrow_mut().try_recv();
                let Some((id, event)) = next else { break };
                grid.heard(id, event);
            }
            let elapsed = Clock::now() - started;
            let mut script = script.borrow_mut();
            script.asks.retain(|&(ask, at)| {
                if elapsed < at {
                    return true;
                }
                let sent = grid.viewer.ask(grid.tiles[0].id, ask);
                println!("asked for {ask:?}: {}", if sent { "sent" } else { "NOT SENT" });
                false
            });
            if script.expand.is_some_and(|(_, at)| elapsed >= at) {
                let (index, _) = script.expand.take().expect("checked");
                grid.expand(index);
            }
            if script.collapse.is_some_and(|at| elapsed >= at) {
                script.collapse = None;
                grid.collapse();
            }
            if script.hide.is_some_and(|at| elapsed >= at) {
                script.hide = None;
                println!("hiding the stage");
                grid.shown.set(false);
                grid.viewer.set_visible(false);
            }
            if script.show.is_some_and(|at| elapsed >= at) {
                script.show = None;
                println!("showing the stage");
                grid.shown.set(true);
                grid.viewer.set_visible(true);
            }
            if script.test_input.is_some_and(|(_, at)| elapsed >= at) {
                let (index, _) = script.test_input.take().expect("checked");
                if let Some(tile) = grid.tiles.get(index) {
                    input_test.set(Some((tile.id, InputTest::Start, elapsed)));
                }
            }
            if let Some((id, step, due)) = input_test.get()
                && elapsed >= due
            {
                input_test.set(input_test_step(&grid.viewer, id, step).map(|next| (id, next, elapsed + 0.2)));
            }
            let over = script.seconds.is_some_and(|seconds| elapsed >= seconds);
            if over || !quit_with.isVisible() {
                let every = grid.tiles.iter().all(|tile| tile.lived.get());
                if over {
                    println!("rmgrid: {}", if every { "every Mac came to life" } else { "not every Mac came to life" });
                }
                std::process::exit(if every { 0 } else { 1 });
            }
        });
        // SAFETY: the block is only ever run on the main thread, by the main run loop.
        let _timer = unsafe { NSTimer::scheduledTimerWithTimeInterval_repeats_block(0.05, true, &tick) };
        app.run();
    }
}
