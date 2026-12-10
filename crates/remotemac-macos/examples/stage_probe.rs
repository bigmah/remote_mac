//! Looks at a stage and its screens in a real window, without getting in the way of whoever is
//! using this Mac: the app has no Dock icon and never activates itself, its one window sits
//! behind everything in the bottom-right corner of the main screen, is never made key and lets
//! every click through. Nothing is typed or clicked for it, no key tap is started, and the
//! screen is not captured: what is drawn is read back from the window's own layers.
//!
//! It prints where the views ended up, what a hit test finds, each viewport a screen reports and
//! how the display link ticked; if there is a second display it moves its window there (still
//! behind everything) to see the stage follow; and it exits by itself after about three seconds.
//!
//!     cargo run -p remotemac-macos --example stage_probe

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::ptr::NonNull;
use std::rc::Rc;
use std::time::Instant;

use block2::RcBlock;
use objc2::rc::{Retained, Weak, autoreleasepool};
use objc2::{AnyThread, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSBitmapImageFileType, NSBitmapImageRep, NSColor, NSColorSpace,
    NSDeviceRGBColorSpace, NSScreen, NSView, NSWindow, NSWindowOcclusionState, NSWindowStyleMask,
};
use objc2_foundation::{NSDate, NSDefaultRunLoopMode, NSDictionary, NSPoint, NSRect, NSRunLoop, NSSize, NSTimer};
use objc2_quartz_core::CALayer;
use remotemac_core::{CursorShape, StreamInfo, VideoCodec};
use remotemac_macos::Rect;
use remotemac_macos::view::{Screen, ScreenHandlers, ScreenMode, Stage, SystemKeyMode, SystemKeyTap};

const WIDE: f64 = 640.0;
const HIGH: f64 = 400.0;

// Where the screens are put, as a web page would say it: from the top-left of the content.
/// A tile.
const TILE: Rect = Rect::new(20.0, 30.0, 160.0, 100.0);
/// The expanded one, and where it is moved to later.
const BIG: Rect = Rect::new(220.0, 60.0, 400.0, 300.0);
const BIGGER: Rect = Rect::new(200.0, 40.0, 421.0, 321.0);
/// One that is given a place but never shown.
const UNSEEN: Rect = Rect::new(20.0, 200.0, 100.0, 80.0);
/// A tile added after the big one, over its bottom-right corner.
const CORNER: Rect = Rect::new(590.0, 330.0, 40.0, 60.0);

// What everything is painted with (sRGB), to tell the pieces apart when the window is read back.
const PAGE: (f64, f64, f64) = (0.1, 0.1, 0.6);
const TEAL: (f64, f64, f64) = (0.0, 0.8, 0.8);
const ORANGE: (f64, f64, f64) = (1.0, 0.5, 0.0);
const PINK: (f64, f64, f64) = (1.0, 0.0, 1.0);
const GREEN: (f64, f64, f64) = (0.0, 0.8, 0.0);
const NAMES: [(&str, (f64, f64, f64)); 6] = [
    ("the page", PAGE),
    ("the tile's picture", TEAL),
    ("the big screen's picture", ORANGE),
    ("the unseen screen's picture", PINK),
    ("the corner tile's picture", GREEN),
    ("black", (0.0, 0.0, 0.0)),
];

struct Probe {
    started: Instant,
    window: Retained<NSWindow>,
    content: Retained<NSView>,
    tile_layer: Retained<CALayer>,
    big_layer: Retained<CALayer>,
    stage: RefCell<Option<Stage>>,
    tile: RefCell<Option<Screen>>,
    big: RefCell<Option<Screen>>,
    unseen: RefCell<Option<Screen>>,
    corner: RefCell<Option<Screen>>,
    /// Every refresh the stage told of: when it arrived (seconds since the start), and the
    /// link's two times.
    refreshes: Rc<RefCell<Vec<(f64, f64, f64)>>>,
    /// The stage's view and the screens' views, to see that they are gone once dropped.
    views: RefCell<Vec<Weak<NSView>>>,
    /// Something every handler given to the stage and the screens holds on to, to see that they
    /// let go of it when dropped.
    held: Rc<()>,
}

impl Probe {
    fn elapsed(&self) -> f64 {
        self.started.elapsed().as_secs_f64()
    }

    /// The rectangle a page frame should come out as in the window's own coordinates (origin
    /// bottom-left): the content view is not flipped and has the window's origin.
    fn expected_in_window(&self, page: Rect) -> NSRect {
        let content = NSRect::new(NSPoint::new(page.x, HIGH - page.y - page.height), NSSize::new(page.width, page.height));
        self.content.convertRect_toView(content, None)
    }

    /// A point of the page (from the top-left) in the window's coordinates (from the bottom-left).
    fn window_point(&self, page_x: f64, page_y: f64) -> (f64, f64) {
        let point = self.content.convertPoint_toView(NSPoint::new(page_x, HIGH - page_y), None);
        (point.x, point.y)
    }

    fn stage_view(&self) -> Option<Retained<NSView>> {
        self.content.subviews().to_vec().pop()
    }

    /// What a click at a point of the page would land on.
    fn hit(&self, page_x: f64, page_y: f64) -> String {
        let (x, y) = self.window_point(page_x, page_y);
        // SAFETY: the frame view is only used here, while the view tree is not being changed.
        let Some(frame_view) = (unsafe { self.content.superview() }) else { return "no frame view".into() };
        let what = match frame_view.hitTest(NSPoint::new(x, y)) {
            None => "nothing".into(),
            Some(view) if view == self.content => "the content view".into(),
            Some(view) => format!("{} at {}", view.class().name().to_string_lossy(), show(view.convertRect_toView(view.bounds(), None))),
        };
        format!("(window {x}, {y}): {what}")
    }

    /// What is drawn at some points of the page: the content view's layers, drawn into a bitmap
    /// by AppKit (nothing is captured off the screen).
    fn drawn(&self, points: &[(&str, f64, f64)]) {
        let bounds = self.content.bounds();
        let Some(bitmap) = self.content.bitmapImageRepForCachingDisplayInRect(bounds) else {
            println!("  no bitmap to draw into");
            return;
        };
        self.content.cacheDisplayInRect_toBitmapImageRep(bounds, &bitmap);
        let scale = bitmap.pixelsWide() as f64 / bounds.size.width;
        for &(what, page_x, page_y) in points {
            // A bitmap's rows count from the top, as a page's do.
            let color = bitmap
                .colorAtX_y((page_x * scale) as isize, (page_y * scale) as isize)
                .and_then(|color| color.colorUsingColorSpace(&NSColorSpace::sRGBColorSpace()));
            let Some(color) = color else {
                println!("  {what} ({page_x}, {page_y}): no colour");
                continue;
            };
            let (r, g, b) = (color.redComponent(), color.greenComponent(), color.blueComponent());
            let distance = |(nr, ng, nb): (f64, f64, f64)| (r - nr).powi(2) + (g - ng).powi(2) + (b - nb).powi(2);
            let (name, _) = NAMES.iter().min_by(|a, b| distance(a.1).total_cmp(&distance(b.1))).expect("some names");
            println!("  {what} ({page_x}, {page_y}): {name}  [{:.2} {:.2} {:.2}]", r, g, b);
        }
    }

    fn first_responder(&self) -> String {
        self.window.firstResponder().map_or("nobody".into(), |responder| responder.class().name().to_string_lossy().into_owned())
    }

    fn refreshes_between(&self, from: f64, to: f64) -> usize {
        self.refreshes.borrow().iter().filter(|(at, _, _)| *at >= from && *at < to).count()
    }

    /// How the refreshes told of between two moments were spaced.
    fn refresh_tally(&self, from: f64, to: f64) {
        let refreshes = self.refreshes.borrow();
        let told: Vec<_> = refreshes.iter().filter(|(at, _, _)| *at >= from && *at < to).collect();
        println!("  refreshes told of between {from} s and {to} s: {}", told.len());
        let periods: Vec<f64> = told.windows(2).map(|pair| (pair[1].1 - pair[0].1) * 1000.0).collect();
        if periods.is_empty() {
            return;
        }
        let mean = periods.iter().sum::<f64>() / periods.len() as f64;
        let least = periods.iter().copied().fold(f64::INFINITY, f64::min);
        let most = periods.iter().copied().fold(0.0, f64::max);
        println!("    between one timestamp and the next: mean {mean:.3} ms, least {least:.3} ms, most {most:.3} ms");
        let ahead = told.iter().map(|(_, timestamp, target)| (target - timestamp) * 1000.0).sum::<f64>() / told.len() as f64;
        println!("    from a refresh's timestamp to its target: mean {ahead:.3} ms");
    }
}

fn show(rect: NSRect) -> String {
    format!("({}, {}, {} × {})", rect.origin.x, rect.origin.y, rect.size.width, rect.size.height)
}

fn verdict(got: NSRect, expected: NSRect) -> &'static str {
    let near = |a: f64, b: f64| (a - b).abs() < 0.001;
    let same = near(got.origin.x, expected.origin.x)
        && near(got.origin.y, expected.origin.y)
        && near(got.size.width, expected.size.width)
        && near(got.size.height, expected.size.height);
    if same { "ok" } else { "WRONG" }
}

/// Do `work` once, `seconds` from now, on the main run loop. (In a pool of its own: an app that
/// is sent no events empties its pool rarely, and what waits in one looks like a leak.)
fn after(seconds: f64, work: impl Fn() + 'static) {
    let block = RcBlock::new(move |_timer: NonNull<NSTimer>| autoreleasepool(|_| work()));
    // SAFETY: the block stays on this thread: the timer is scheduled on the main run loop, which runs it.
    unsafe { NSTimer::scheduledTimerWithTimeInterval_repeats_block(seconds, false, &block) };
}

fn stream(pixels_wide: f64, pixels_high: f64) -> StreamInfo {
    StreamInfo {
        width: pixels_wide as u16,
        height: pixels_high as u16,
        display_points_width: 1280,
        display_points_height: 800,
        fps: 60,
        codec: VideoCodec::Hevc,
        chroma_444: false,
        cursor_in_video: false,
        display_refresh: 60,
        display_made_for_viewer: false,
    }
}

/// A 16 × 16 see-through picture as PNG data: a pointer shape to hand to a screen.
fn pointer_png() -> Vec<u8> {
    // SAFETY: no planes are given, so the rep makes its own; the colour space name is AppKit's constant.
    let rep = unsafe {
        NSBitmapImageRep::initWithBitmapDataPlanes_pixelsWide_pixelsHigh_bitsPerSample_samplesPerPixel_hasAlpha_isPlanar_colorSpaceName_bytesPerRow_bitsPerPixel(
            NSBitmapImageRep::alloc(),
            std::ptr::null_mut(),
            16,
            16,
            8,
            4,
            true,
            false,
            NSDeviceRGBColorSpace,
            0,
            0,
        )
    };
    // SAFETY: no properties are given.
    let data = rep.and_then(|rep| unsafe { rep.representationUsingType_properties(NSBitmapImageFileType::PNG, &NSDictionary::new()) });
    data.map(|data| data.to_vec()).unwrap_or_default()
}

fn color((red, green, blue): (f64, f64, f64)) -> Retained<NSColor> {
    NSColor::colorWithSRGBRed_green_blue_alpha(red, green, blue, 1.0)
}

fn layer(paint: (f64, f64, f64)) -> Retained<CALayer> {
    let layer = CALayer::new();
    layer.setBackgroundColor(Some(&color(paint).CGColor()));
    layer
}

fn main() {
    let mtm = MainThreadMarker::new().expect("the main thread");
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    autoreleasepool(|_| set_up(mtm));

    // The run loop is turned by hand, a pool to each turn: `NSApplication.run` empties its pool
    // only when an event comes, and none is sent to an app that stays in the background, so that
    // what waits in the pool would look like a leak. (Events are not taken off the queue at all:
    // the pointer passing over the window is not handed to the screens either.)
    app.finishLaunching();
    loop {
        autoreleasepool(|_| {
            // SAFETY: the mode is Foundation's constant.
            NSRunLoop::mainRunLoop().runMode_beforeDate(unsafe { NSDefaultRunLoopMode }, &NSDate::dateWithTimeIntervalSinceNow(0.05));
        });
    }
}

/// Make the window, the stage and the screens, and say what is to happen when.
fn set_up(mtm: MainThreadMarker) {
    // The window: titled, 640 × 400 inside, in the bottom-right corner of the main screen.
    let content_rect = NSRect::new(NSPoint::ZERO, NSSize::new(WIDE, HIGH));
    // SAFETY: an ordinary window, made on the main thread and kept until the process exits.
    let window = unsafe {
        NSWindow::initWithContentRect_styleMask_backing_defer(NSWindow::alloc(mtm), content_rect, NSWindowStyleMask::Titled, NSBackingStoreType::Buffered, false)
    };
    // SAFETY: it is held in `Probe` for as long as the process lives.
    unsafe { window.setReleasedWhenClosed(false) };
    window.setIgnoresMouseEvents(true); // clicks go to whatever is behind it: nobody makes it key by accident
    let screen = NSScreen::mainScreen(mtm);
    if let Some(screen) = &screen {
        let visible = screen.visibleFrame();
        let frame = window.frame();
        window.setFrameOrigin(NSPoint::new(visible.origin.x + visible.size.width - frame.size.width, visible.origin.y));
    }

    // Standing in for the web view: a plain coloured view.
    let content = NSView::initWithFrame(NSView::alloc(mtm), content_rect);
    content.setWantsLayer(true);
    if let Some(layer) = content.layer() {
        layer.setBackgroundColor(Some(&color(PAGE).CGColor()));
    }
    window.setContentView(Some(&content));
    window.orderBack(None);

    let probe = Rc::new(Probe {
        started: Instant::now(),
        window,
        content,
        tile_layer: layer(TEAL),
        big_layer: layer(ORANGE),
        stage: RefCell::new(None),
        tile: RefCell::new(None),
        big: RefCell::new(None),
        unseen: RefCell::new(None),
        corner: RefCell::new(None),
        refreshes: Rc::new(RefCell::new(Vec::new())),
        views: RefCell::new(Vec::new()),
        held: Rc::new(()),
    });
    let scale = probe.window.backingScaleFactor();
    println!(
        "window {} on a screen of {} fps at {} px/pt; accessibility permission: {}",
        show(probe.window.frame()),
        screen.map_or(0, |screen| screen.maximumFramesPerSecond()),
        scale,
        SystemKeyTap::is_permitted(),
    );

    // The stage, told of refreshes through two plain functions.
    let stage = {
        let refreshes = probe.refreshes.clone();
        let started = probe.started;
        let (held, also_held) = (probe.held.clone(), probe.held.clone());
        let refresh = move |timestamp: f64, target: f64| {
            let _ = &held;
            refreshes.borrow_mut().push((started.elapsed().as_secs_f64(), timestamp, target));
        };
        let set_display_fps = move |fps: usize| {
            let _ = &also_held;
            println!("[{:4.0} ms] set_display_fps({fps})", started.elapsed().as_secs_f64() * 1000.0);
        };
        // SAFETY: the window is a live NSWindow that `probe` keeps for longer than the stage, and this is the main thread.
        unsafe { Stage::attach_with(Retained::as_ptr(&probe.window).cast_mut().cast::<c_void>(), refresh, set_display_fps) }
    };

    let handlers = |name: &'static str| {
        let started = probe.started;
        let held = probe.held.clone();
        let ms = move || {
            let _ = &held;
            started.elapsed().as_secs_f64() * 1000.0
        };
        let (input_ms, viewport_ms, minimize_ms) = (ms.clone(), ms.clone(), ms);
        ScreenHandlers {
            on_input: Box::new(move |event| println!("[{:4.0} ms] {name}: on_input({event:?})", input_ms())),
            on_viewport: Box::new(move |viewport| println!("[{:4.0} ms] {name}: on_viewport({viewport:?})", viewport_ms())),
            on_minimize: Box::new(move || println!("[{:4.0} ms] {name}: on_minimize()", minimize_ms())),
        }
    };
    let tile = stage.add_screen(&probe.tile_layer, handlers("tile"));
    let big = stage.add_screen(&probe.big_layer, handlers("big"));
    let unseen = stage.add_screen(&layer(PINK), handlers("unseen"));
    let corner = stage.add_screen(&layer(GREEN), handlers("corner"));
    println!("new screens: viewport {:?}, mode {:?}; stage hidden: {}", tile.viewport(), tile.mode(), stage.is_hidden());

    tile.set_frame(TILE);
    tile.set_hidden(false);
    big.set_system_key_mode(SystemKeyMode::Never); // no key tap on this Mac, whatever else happens
    big.set_frame(BIG);
    big.set_stream(&stream(BIG.width * scale, BIG.width / 1.6 * scale));
    big.set_mode(ScreenMode::Expanded);
    big.set_hidden(false);
    big.set_sends_input(true);
    unseen.set_frame(UNSEEN); // and left hidden
    corner.set_frame(CORNER);
    corner.set_hidden(false);

    // Pointer shapes: one with a picture, the same one again by its id alone, one that is not a
    // picture, and more than the cache holds. (The pointer itself is never touched: the window
    // is not key.)
    let png = pointer_png();
    let shape = |id: u64, png: Vec<u8>| CursorShape { id, hot_x: 1.0, hot_y: 1.0, width: 16.0, height: 16.0, png };
    big.set_cursor(&shape(1, png.clone()));
    big.set_cursor(&shape(1, Vec::new()));
    big.set_cursor(&shape(2, b"not a picture".to_vec()));
    for id in 3..260 {
        big.set_cursor(&shape(id, png.clone()));
    }
    println!("pointer shapes: a {}-byte PNG, set {} times", png.len(), 2 + 1 + 257);

    *probe.stage.borrow_mut() = Some(stage);
    *probe.tile.borrow_mut() = Some(tile);
    *probe.big.borrow_mut() = Some(big);
    *probe.unseen.borrow_mut() = Some(unseen);
    *probe.corner.borrow_mut() = Some(corner);

    // 0.5 s: where everything is.
    after(0.5, {
        let probe = probe.clone();
        move || {
            println!("--- {:.2} s: placement", probe.elapsed());
            let visible = probe.window.occlusionState().contains(NSWindowOcclusionState::Visible);
            println!("app active: {}; window key: {}; window visible on screen: {}", NSApplication::sharedApplication(mtm).isActive(), probe.window.isKeyWindow(), visible);
            let Some(stage_view) = probe.stage_view() else {
                println!("WRONG: the content view has no subview");
                return;
            };
            let in_window = |view: &NSView| view.convertRect_toView(view.bounds(), None);
            println!("frames in window coordinates (origin bottom-left), against where a top-left placement should land:");
            let got = in_window(&stage_view);
            let expected = probe.expected_in_window(Rect::new(0.0, 0.0, WIDE, HIGH));
            println!("  stage   {}  expected {}  {}  (flipped: {})", show(got), show(expected), verdict(got, expected), stage_view.isFlipped());
            let screens = stage_view.subviews().to_vec();
            // The expanded one is last among the stage's views (in front); the tiles are in the order they were added.
            for (index, (name, page)) in [("tile  ", TILE), ("unseen", UNSEEN), ("corner", CORNER), ("big   ", BIG)].into_iter().enumerate() {
                let Some(view) = screens.get(index) else { continue };
                let got = in_window(view);
                let expected = probe.expected_in_window(page);
                println!("  {name}  {}  expected {}  {}  (flipped: {}, hidden: {})", show(got), show(expected), verdict(got, expected), view.isFlipped(), view.isHidden());
            }

            // The pictures, as Core Animation has them, in the content view's layer.
            let Some(content_layer) = probe.content.layer() else { return };
            let in_content = |layer: &CALayer| layer.convertRect_toLayer(layer.bounds(), Some(&content_layer));
            println!("pictures in the content view's layer (origin bottom-left), by Core Animation's own reckoning:");
            // The tile has no stream yet: 16:9 in 160 × 100 is 160 × 90, 5 from the bottom.
            let got = in_content(&probe.tile_layer);
            let expected = NSRect::new(NSPoint::new(TILE.x, HIGH - TILE.y - TILE.height + 5.0), NSSize::new(160.0, 90.0));
            println!("  tile   {}  expected {}  {}", show(got), show(expected), verdict(got, expected));
            // The big one shows a 1280 × 800 display: 400 × 250 in 400 × 300, 25 from the bottom.
            let got = in_content(&probe.big_layer);
            let expected = NSRect::new(NSPoint::new(BIG.x, HIGH - BIG.y - BIG.height + 25.0), NSSize::new(400.0, 250.0));
            println!("  big    {}  expected {}  {}", show(got), show(expected), verdict(got, expected));

            println!("what is drawn (page coordinates, origin top-left):");
            probe.drawn(&[
                ("middle of the tile", TILE.x + 80.0, TILE.y + 50.0),
                ("the bar above the tile's picture", TILE.x + 80.0, TILE.y + 2.0),
                ("middle of the big screen", BIG.x + 200.0, BIG.y + 150.0),
                ("the bar above the big screen's picture", BIG.x + 200.0, BIG.y + 10.0),
                ("where the unseen screen is", UNSEEN.x + 50.0, UNSEEN.y + 40.0),
                ("the corner tile, clear of the big screen", 625.0, 360.0),
                ("the corner tile, where the big screen's bar is over it", 600.0, 355.0),
                ("the page", 200.0, 390.0),
            ]);

            println!("hit tests:");
            println!("  over the tile {}", probe.hit(TILE.x + 80.0, TILE.y + 50.0));
            println!("  over the expanded screen {}", probe.hit(BIG.x + 200.0, BIG.y + 150.0));
            println!("  in its black bar, top-left corner {}", probe.hit(BIG.x + 1.0, BIG.y + 1.0));
            println!("  one point left of it {}", probe.hit(BIG.x - 1.0, BIG.y + 150.0));
            println!("  where the corner tile overlaps it {}", probe.hit(600.0, 355.0));
            println!("  over the corner tile, clear of it {}", probe.hit(625.0, 360.0));
            println!("  over the screen that is hidden {}", probe.hit(UNSEEN.x + 50.0, UNSEEN.y + 40.0));
            println!("  elsewhere {}", probe.hit(200.0, 390.0));

            println!("where a click would be on the remote screen (0, 0 is its top-left):");
            if let Some(big) = probe.big.borrow().as_ref() {
                // The picture is 400 × 250, 25 below the top of the screen's frame.
                for (what, page_x, page_y) in [
                    ("top-left of the picture", BIG.x, BIG.y + 25.0),
                    ("bottom-right of the picture", BIG.x + 400.0, BIG.y + 275.0),
                    ("a quarter across, a fifth down", BIG.x + 100.0, BIG.y + 25.0 + 50.0),
                    ("in the bar above the picture", BIG.x + 200.0, BIG.y + 5.0),
                ] {
                    let (x, y) = probe.window_point(page_x, page_y);
                    println!("  {what}: {:?}", big.normalized_in_window(x, y));
                }
                println!("big: viewport {:?}, mode {:?}", big.viewport(), big.mode());
            }
            println!("first responder: {}", probe.first_responder());
        }
    });

    // 1.0 s: the big screen is given two new sizes one after the other; one viewport should
    // follow, 0.15 s later. The host answers a little short, as it does when it rounds to even.
    after(1.0, {
        let probe = probe.clone();
        move || {
            println!("--- {:.2} s: the big screen is resized twice", probe.elapsed());
            if let Some(big) = probe.big.borrow().as_ref() {
                big.set_frame(Rect::new(210.0, 50.0, 410.0, 310.0));
                big.set_frame(BIGGER);
            }
        }
    });
    after(1.4, {
        let probe = probe.clone();
        move || {
            println!("--- {:.2} s: a stream two pixels short each way", probe.elapsed());
            let scale = probe.window.backingScaleFactor();
            // 421 × 321 fits a 1.6 picture of 421 × 263, 29 from the bottom.
            if let Some(big) = probe.big.borrow().as_ref() {
                big.set_stream(&stream(421.0 * scale - 2.0, 263.0 * scale - 2.0));
            }
            let Some(content_layer) = probe.content.layer() else { return };
            let got = probe.big_layer.convertRect_toLayer(probe.big_layer.bounds(), Some(&content_layer));
            let expected = NSRect::new(
                NSPoint::new(BIGGER.x + 1.0 / scale, HIGH - BIGGER.y - BIGGER.height + 29.0 + 1.0 / scale),
                NSSize::new(421.0 - 2.0 / scale, 263.0 - 2.0 / scale),
            );
            println!("  big picture, pixel for pixel: {}  expected {}  {}", show(got), show(expected), verdict(got, expected));
        }
    });

    // 1.6 s: the stage is hidden; no refreshes should be told of until it is shown again.
    after(1.6, {
        let probe = probe.clone();
        move || {
            println!("--- {:.2} s: the stage is hidden", probe.elapsed());
            if let Some(stage) = probe.stage.borrow().as_ref() {
                stage.set_hidden(true);
                println!("  stage hidden: {}", stage.is_hidden());
            }
            println!("  over the expanded screen {}", probe.hit(BIGGER.x + 200.0, BIGGER.y + 150.0));
            println!("  first responder: {}", probe.first_responder());
        }
    });
    after(2.0, {
        let probe = probe.clone();
        move || {
            println!("--- {:.2} s: the stage is shown again", probe.elapsed());
            println!("  refreshes while hidden (1.65 s to 2.0 s): {}", probe.refreshes_between(1.65, 2.0));
            if let Some(stage) = probe.stage.borrow().as_ref() {
                stage.set_hidden(false);
            }
            println!("  first responder: {}", probe.first_responder());
        }
    });

    // 2.4 s: the big screen becomes a tile again.
    after(2.4, {
        let probe = probe.clone();
        move || {
            println!("--- {:.2} s: the big screen becomes a tile", probe.elapsed());
            println!("  refreshes since it was shown again (2.05 s to 2.4 s): {}", probe.refreshes_between(2.05, 2.4));
            if let Some(big) = probe.big.borrow().as_ref() {
                big.set_mode(ScreenMode::Tile);
                println!("  mode: {:?}", big.mode());
            }
            println!("  over what was the expanded screen {}", probe.hit(BIGGER.x + 200.0, BIGGER.y + 150.0));
            println!("  first responder: {}", probe.first_responder());
        }
    });
    after(2.6, {
        let probe = probe.clone();
        move || {
            println!("--- {:.2} s: what is drawn now that all are tiles", probe.elapsed());
            probe.drawn(&[("the corner tile, where it overlaps the one that was big", 600.0, 355.0), ("middle of the one that was big", BIGGER.x + 200.0, BIGGER.y + 150.0)]);
        }
    });

    // 2.8 s: to the other display, if there is one: the link and the screens should follow.
    after(2.8, {
        let probe = probe.clone();
        move || {
            let here = probe.window.screen();
            let other = NSScreen::screens(mtm).to_vec().into_iter().find(|screen| Some(screen) != here.as_ref());
            let Some(other) = other else {
                println!("--- {:.2} s: there is no other display to move to", probe.elapsed());
                return;
            };
            println!("--- {:.2} s: the window moves to a display of {} fps at {} px/pt", probe.elapsed(), other.maximumFramesPerSecond(), other.backingScaleFactor());
            let visible = other.visibleFrame();
            let frame = probe.window.frame();
            probe.window.setFrameOrigin(NSPoint::new(visible.origin.x + visible.size.width - frame.size.width, visible.origin.y));
        }
    });

    // 3.2 s: everything is dropped; 3.4 s: the tally, and out.
    let dropped_at = Rc::new(Cell::new(0.0));
    after(3.2, {
        let probe = probe.clone();
        let dropped_at = dropped_at.clone();
        move || {
            println!("--- {:.2} s: the screens and the stage are dropped", probe.elapsed());
            println!("  app active: {}; window key: {}", NSApplication::sharedApplication(mtm).isActive(), probe.window.isKeyWindow());
            println!("  handlers holding on to what they were given: {}", Rc::strong_count(&probe.held) - 1);
            if let Some(stage_view) = probe.stage_view() {
                let mut views = probe.views.borrow_mut();
                views.push(Weak::from_retained(&stage_view));
                views.extend(stage_view.subviews().to_vec().iter().map(Weak::from_retained));
            }
            probe.tile.borrow_mut().take();
            println!("  subviews of the stage after the tile is dropped: {}", probe.stage_view().map_or(0, |stage| stage.subviews().len()));
            probe.big.borrow_mut().take();
            probe.corner.borrow_mut().take();
            // The stage goes before the last of its screens, which must not mind.
            probe.stage.borrow_mut().take();
            probe.unseen.borrow_mut().take();
            dropped_at.set(probe.elapsed());
            println!("  handlers still holding on, the views not yet gone ({} alive): {}", probe.views.borrow().iter().filter(|view| view.load().is_some()).count(), Rc::strong_count(&probe.held) - 1);
            println!("  subviews of the content view: {}", probe.content.subviews().len());
            println!("  the pictures' layers still in a layer tree: {} {}", probe.tile_layer.superlayer().is_some(), probe.big_layer.superlayer().is_some());
        }
    });
    after(3.4, {
        let probe = probe.clone();
        move || {
            println!("--- {:.2} s: afterwards", probe.elapsed());
            let alive = probe.views.borrow().iter().filter(|view| view.load().is_some()).count();
            println!("  views still alive, of the {} there were: {alive}", probe.views.borrow().len());
            println!("  refreshes after the stage was dropped: {}", probe.refreshes_between(dropped_at.get() + 0.02, 10.0));
            println!("the display link:");
            probe.refresh_tally(0.5, 1.5);
            probe.refresh_tally(2.9, 3.15);
            std::process::exit(0);
        }
    });
}
