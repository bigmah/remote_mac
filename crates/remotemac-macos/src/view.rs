//! The viewer's views: a stage laid over a window's content, and on it one screen per remote Mac,
//! which shows that Mac's picture and turns the mouse and keyboard here into input for it.
//! (Port of `App/Sources/Viewer/RemoteDisplayView.swift`, for many screens in one window.)
//!
//! Everything here belongs to the main thread.

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::HashMap;
use std::ffi::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr::NonNull;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchTime, MainThreadBound};
use objc2::rc::{Retained, Weak};
use objc2::runtime::{AnyObject, NSObject};
use objc2::{AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, Message, define_class, msg_send, sel};
use objc2_app_kit::{
    NSAutoresizingMaskOptions, NSBitmapImageRep, NSColor, NSCursor, NSEvent, NSEventMask, NSEventType, NSImage, NSResponder, NSScreen,
    NSTrackingArea, NSTrackingAreaOptions, NSView, NSWindow, NSWindowDidBecomeKeyNotification, NSWindowDidChangeBackingPropertiesNotification,
    NSWindowDidChangeScreenNotification, NSWindowDidEnterFullScreenNotification, NSWindowDidExitFullScreenNotification,
    NSWindowDidResignKeyNotification, NSWindowStyleMask,
};
use objc2_core_foundation::{CFMachPort, CFRetained, CFRunLoop, CFRunLoopSource, kCFRunLoopCommonModes};
use objc2_core_graphics::{
    CGEvent, CGEventField, CGEventMask, CGEventTapLocation, CGEventTapOptions, CGEventTapPlacement, CGEventTapProxy, CGEventType,
};
use objc2_foundation::{
    NSComparisonResult, NSData, NSNotification, NSNotificationCenter, NSPoint, NSRect, NSRunLoop, NSRunLoopCommonModes, NSSize,
};
use objc2_quartz_core::{CADisplayLink, CAFrameRateRange, CALayer, CATransaction};
use remotemac_core::{CursorShape, InputEvent, StreamInfo};

use crate::Rect;
use crate::input::INJECTED_MARKER;
use crate::presenter::FramePresenter;

/// How much room a screen has for its picture, and what the display it is on can do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Viewport {
    pub pixels_wide: usize,
    pub pixels_high: usize,
    /// How many frames a second the display can show (120 on a ProMotion display).
    pub display_fps: usize,
    /// Pixels per point (2 on a Retina display).
    pub scale: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScreenMode {
    /// One of many, to look at: clicks go through it to whatever is underneath, and nothing
    /// typed or done over it is sent.
    Tile,
    /// The one being worked on: it takes the keyboard and the pointer.
    Expanded,
}

/// When shortcuts the system keeps for itself (⌘Tab, ⌘Space, Mission Control…) are sent to the
/// remote Mac instead (see [`SystemKeyTap`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SystemKeyMode {
    FullScreenOnly,
    Always,
    Never,
}

/// What a screen tells whoever made it. All called on the main thread.
pub struct ScreenHandlers {
    /// Something typed, clicked, moved or scrolled, for the remote Mac. Only ever called for an
    /// expanded screen that sends input (see [`Screen::set_sends_input`]).
    pub on_input: Box<dyn Fn(InputEvent)>,
    /// The room for the picture changed, or the display it is on did (already debounced).
    pub on_viewport: Box<dyn Fn(Viewport)>,
    /// ⌃⌥⎋ was pressed on an expanded screen: the way back out, since everything else typed
    /// goes to the remote Mac.
    pub on_minimize: Box<dyn Fn()>,
}

// MARK: The pure parts

/// The escape key.
const ESCAPE: u16 = 53;

// The modifier bits of an event's flags: the same in `NSEvent.modifierFlags` and in a `CGEvent`'s.
const SHIFT: u32 = 1 << 17;
const CONTROL: u32 = 1 << 18;
const OPTION: u32 = 1 << 19;
const COMMAND: u32 = 1 << 20;
const FUNCTION: u32 = 1 << 23;

/// ⌃⌥⎋: escape with Control and Option down, and neither Command nor Shift.
fn is_minimize_chord(code: u16, modifiers: u32) -> bool {
    code == ESCAPE && modifiers & CONTROL != 0 && modifiers & OPTION != 0 && modifiers & (COMMAND | SHIFT) == 0
}

/// What becomes of a key press or release.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyVerdict {
    /// It is the ⌃⌥⎋ that asks for the way out: say so, and keep it from everyone else.
    Minimize,
    /// It belongs to a ⌃⌥⎋ already acted on: keep it from everyone.
    Swallow,
    /// An ordinary key.
    Pass,
}

/// Decide about one key event. `escape_held` says that the ⎋ of a ⌃⌥⎋ that was acted on is
/// still down: its repeats and its release are swallowed whoever has the keyboard by then (the
/// screen is likely a tile again by the time the key comes up). Only a screen that has the
/// keyboard starts one. Returns the verdict and what `escape_held` is afterwards.
fn escape_step(escape_held: bool, code: u16, down: bool, is_repeat: bool, modifiers: u32, has_keyboard: bool) -> (KeyVerdict, bool) {
    let mut held = escape_held;
    if code == ESCAPE && held {
        if !down {
            return (KeyVerdict::Swallow, false);
        }
        if is_repeat {
            return (KeyVerdict::Swallow, true);
        }
        held = false; // pressed anew: its release was never seen
    }
    if has_keyboard && down && is_minimize_chord(code, modifiers) {
        return (if is_repeat { KeyVerdict::Swallow } else { KeyVerdict::Minimize }, true);
    }
    (KeyVerdict::Pass, held)
}

/// The key codes of the modifiers that `modifiers` says are down, in the order they are let go.
fn modifier_keys_held(modifiers: u32) -> Vec<u16> {
    const CODES: [(u32, u16); 5] = [(COMMAND, 55), (SHIFT, 56), (OPTION, 58), (CONTROL, 59), (FUNCTION, 63)];
    CODES.iter().filter(|(flag, _)| modifiers & flag != 0).map(|&(_, code)| code).collect()
}

/// Where a point is on the remote screen, as fractions of the picture from its top-left corner.
/// `x`, `y` and `video` are in a view whose y axis points up, as a screen's view's does.
fn normalize(x: f64, y: f64, video: Rect) -> (f32, f32) {
    if !(video.width > 0.0 && video.height > 0.0) {
        return (0.0, 0.0);
    }
    let across = (x - video.x) / video.width;
    let down = 1.0 - (y - video.y) / video.height; // remote origin is top-left
    (across.clamp(0.0, 1.0) as f32, down.clamp(0.0, 1.0) as f32)
}

/// Where the picture goes in a view with these bounds: as large as fits with the remote
/// display's shape, in the middle. `stream_pixels` is the size of the frames, `scale` the pixels
/// per point of the display the view is on. None for a view with no size.
fn fit_picture(bounds: Rect, aspect: f64, stream_pixels: (f64, f64), scale: f64) -> Option<Rect> {
    if !(bounds.width > 0.0 && bounds.height > 0.0) {
        return None;
    }
    let mut rect = bounds;
    if bounds.width / bounds.height > aspect {
        rect.width = (bounds.height * aspect).round();
        rect.x = ((bounds.width - rect.width) / 2.0).round();
    } else {
        rect.height = (bounds.width / aspect).round();
        rect.y = ((bounds.height - rect.height) / 2.0).round();
    }
    // The host rounds the stream to even pixel counts, so it can come out a pixel or two off the
    // space there is. Stretching a picture by a pixel resamples all of it and softens every
    // glyph: show it pixel for pixel instead, centred on whole device pixels.
    let exact = (stream_pixels.0 / scale, stream_pixels.1 / scale);
    if exact.0 > 0.0 && exact.1 > 0.0 && (exact.0 - rect.width).abs() * scale <= 4.0 && (exact.1 - rect.height).abs() * scale <= 4.0 {
        rect.x += ((rect.width - exact.0) * scale / 2.0).floor() / scale;
        rect.y += ((rect.height - exact.1) * scale / 2.0).floor() / scale;
        rect.width = exact.0;
        rect.height = exact.1;
    }
    Some(rect)
}

/// The shape of the picture, and the size of its frames in pixels. None for a stream of no size.
///
/// The shape is the remote *display's*, not the stream's: the stream's pixel size follows the
/// room this screen has (and is rounded to even numbers), so going by it would chase its own tail.
fn picture_shape(info: &StreamInfo) -> Option<(f64, (f64, f64))> {
    if info.width == 0 || info.height == 0 {
        return None;
    }
    let aspect = if info.display_points_width > 0 && info.display_points_height > 0 {
        f64::from(info.display_points_width) / f64::from(info.display_points_height)
    } else {
        f64::from(info.width) / f64::from(info.height)
    };
    Some((aspect, (f64::from(info.width), f64::from(info.height))))
}

/// A screen's refresh rate as it is used: 60 when the screen does not say.
fn usable_fps(fps: Option<isize>) -> usize {
    match fps {
        Some(fps) if fps > 0 => fps as usize,
        _ => 60,
    }
}

/// What a view of `width` × `height` points offers on a display with `scale` pixels per point.
fn viewport_for(width: f64, height: f64, scale: f64, display_fps: usize) -> Viewport {
    Viewport { pixels_wide: (width * scale) as usize, pixels_high: (height * scale) as usize, display_fps, scale: scale.round() as usize }
}

/// Whether `point` is in `rect`, as `CGRectContainsPoint` has it: the far edges are outside.
fn contains(rect: NSRect, point: NSPoint) -> bool {
    rect.size.width > 0.0
        && rect.size.height > 0.0
        && point.x >= rect.origin.x
        && point.x < rect.origin.x + rect.size.width
        && point.y >= rect.origin.y
        && point.y < rect.origin.y + rect.size.height
}

fn ns_rect(rect: Rect) -> NSRect {
    NSRect::new(NSPoint::new(rect.x, rect.y), NSSize::new(rect.width, rect.height))
}

fn rect_of(rect: NSRect) -> Rect {
    Rect::new(rect.origin.x, rect.origin.y, rect.size.width, rect.size.height)
}

// MARK: Small things the views share

/// Whether an event is one this app injected on the host side: a viewer on the same Mac
/// (connected to itself) must never forward those again, or one key press would echo between
/// the two roles forever.
fn is_ours(event: Option<&CGEvent>) -> bool {
    event.is_some_and(|event| CGEvent::integer_value_field(Some(event), CGEventField::EventSourceUserData) == INJECTED_MARKER)
}

/// An event's modifier flags as they go on the wire.
fn modifiers(event: &NSEvent) -> u32 {
    event.modifierFlags().0 as u32
}

fn same(a: &AnyObject, b: &AnyObject) -> bool {
    std::ptr::eq(a, b)
}

/// Do something that AppKit or Core Graphics called for: a panic must not travel back through
/// their frames.
fn guarded<R>(fallback: R, work: impl FnOnce() -> R) -> R {
    match catch_unwind(AssertUnwindSafe(work)) {
        Ok(value) => value,
        Err(_) => {
            remotemac_core::error!("view: a panic was stopped before it reached AppKit");
            fallback
        }
    }
}

/// How many frames per second the screen a window is on can show (120 on a ProMotion display).
fn display_fps(window: Option<&NSWindow>, mtm: MainThreadMarker) -> usize {
    let screen = window.and_then(|window| window.screen()).or_else(|| NSScreen::mainScreen(mtm));
    usable_fps(screen.map(|screen| screen.maximumFramesPerSecond()))
}

thread_local! {
    /// The pointer shown over a picture that has the pointer drawn into it by the host: nothing.
    static TRANSPARENT_CURSOR: Retained<NSCursor> = {
        let image = NSImage::initWithSize(NSImage::alloc(), NSSize::new(1.0, 1.0));
        NSCursor::initWithImage_hotSpot(NSCursor::alloc(), &image, NSPoint::ZERO)
    };
}

/// Which pointer this Mac shows over a picture it works on.
///
/// The host either draws its pointer into the picture, when the one here is hidden over it, or
/// leaves it out and says what it looks like, when the one here takes that shape. Which of the
/// two it is changes while a screen is open (a tile has the pointer in its picture, and opened
/// up it has not), and the two things the host says arrive in either order: neither may be
/// what makes the pointer appear, or there are times it does not.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Pointer {
    /// The host draws its pointer into the picture.
    in_video: bool,
    /// The shape the host last said its pointer has, if there is a picture of it here.
    shape: Option<u64>,
}

/// What a [`Pointer`] comes to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PointerLooks {
    /// The picture has the pointer in it.
    Hidden,
    /// The host has not said what its pointer looks like, or said a shape it has sent no
    /// picture of: a pointer of some kind beats none.
    Arrow,
    Shape(u64),
}

impl Pointer {
    fn looks(self) -> PointerLooks {
        match (self.in_video, self.shape) {
            (true, _) => PointerLooks::Hidden,
            (false, Some(id)) => PointerLooks::Shape(id),
            (false, None) => PointerLooks::Arrow,
        }
    }

    /// The host said whether the pointer is in the picture it sends.
    fn streamed(self, in_video: bool) -> Self {
        Self { in_video, ..self }
    }

    /// The host said its pointer has the shape `id`. `pictured`: there is a picture of that
    /// shape here. (Kept while the host draws the pointer too: it is what the pointer here
    /// looks like the moment the host stops.)
    fn shaped(self, id: u64, pictured: bool) -> Self {
        Self { shape: pictured.then_some(id), ..self }
    }
}

// MARK: The stage

/// What the stage tells about the display its window is on.
struct DisplayClock {
    /// The display refreshed at the first time and will next at the second.
    refresh: Box<dyn Fn(f64, f64)>,
    /// How many times a second the display refreshes.
    set_display_fps: Box<dyn Fn(usize)>,
}

/// Something a view was given to call, kept for as long as whoever made the view keeps it and
/// not for as long as the view lasts: AppKit may hold on to a view for a while after it has been
/// let go of (in an autorelease pool that an app in the background empties rarely), and what a
/// handler holds on to must not wait for that.
struct Kept<T>(RefCell<Option<Rc<T>>>);

impl<T> Kept<T> {
    fn new(value: T) -> Self {
        Self(RefCell::new(Some(Rc::new(value))))
    }

    /// For one call. None once it has been let go of.
    fn get(&self) -> Option<Rc<T>> {
        self.0.borrow().clone()
    }

    /// Let go of it: now, or when the call that is using it returns.
    fn let_go(&self) {
        self.0.borrow_mut().take();
    }
}

define_class!(
    // What the stage's display link calls on every refresh. (A link holds on to its target; this
    // way it does not hold on to the stage's view.)
    //
    // SAFETY: NSObject has no subclassing requirements, and this type does not implement `Drop`.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = Rc<Kept<DisplayClock>>]
    struct RefreshTarget;

    impl RefreshTarget {
        #[unsafe(method(refreshed:))]
        fn refreshed(&self, link: &CADisplayLink) {
            guarded((), || {
                if let Some(clock) = self.ivars().get() {
                    (clock.refresh)(link.timestamp(), link.targetTimestamp());
                }
            });
        }
    }
);

impl RefreshTarget {
    fn new(mtm: MainThreadMarker, clock: Rc<Kept<DisplayClock>>) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(clock);
        // SAFETY: `init` is NSObject's designated initialiser.
        unsafe { msg_send![super(this), init] }
    }
}

struct StageIvars {
    clock: Rc<Kept<DisplayClock>>,
    refresh_link: RefCell<Option<Retained<CADisplayLink>>>,
    /// How many screens have been added.
    screens_added: Cell<u64>,
}

define_class!(
    // SAFETY: NSView may be subclassed; the methods overridden keep its rules (`hitTest:` returns
    // a view of this one's tree or nil), and this type does not implement `Drop`.
    #[unsafe(super(NSView, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = StageIvars]
    struct StageView;

    impl StageView {
        // Top-left origin, as a web page has it: the frames it gives can be used as they are.
        #[unsafe(method(isFlipped))]
        fn objc_is_flipped(&self) -> bool {
            true
        }

        #[unsafe(method(isOpaque))]
        fn objc_is_opaque(&self) -> bool {
            false
        }

        /// The stage is not there for the mouse, except where an expanded screen is: everything
        /// else goes to what is underneath as if the stage were not there.
        #[unsafe(method_id(hitTest:))]
        fn objc_hit_test(&self, point: NSPoint) -> Option<Retained<NSView>> {
            guarded(None, || self.expanded_screen_at(point))
        }

        #[unsafe(method(viewDidMoveToWindow))]
        fn objc_view_did_move_to_window(&self) {
            // SAFETY: NSView implements `viewDidMoveToWindow`, which takes and returns nothing.
            let _: () = unsafe { msg_send![super(self), viewDidMoveToWindow] };
            guarded((), || self.moved_to_window());
        }

        #[unsafe(method(viewDidHide))]
        fn objc_view_did_hide(&self) {
            // SAFETY: NSView implements `viewDidHide`, which takes and returns nothing.
            let _: () = unsafe { msg_send![super(self), viewDidHide] };
            guarded((), || self.pause_link());
        }

        #[unsafe(method(viewDidUnhide))]
        fn objc_view_did_unhide(&self) {
            // SAFETY: NSView implements `viewDidUnhide`, which takes and returns nothing.
            let _: () = unsafe { msg_send![super(self), viewDidUnhide] };
            guarded((), || self.pause_link());
        }

        #[unsafe(method(windowDisplayChanged:))]
        fn objc_window_display_changed(&self, note: &NSNotification) {
            guarded((), || self.window_display_changed(note));
        }
    }
);

impl StageView {
    fn new(mtm: MainThreadMarker, clock: DisplayClock) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(StageIvars { clock: Rc::new(Kept::new(clock)), refresh_link: RefCell::new(None), screens_added: Cell::new(0) });
        // SAFETY: `initWithFrame:` is NSView's designated initialiser.
        let this: Retained<Self> = unsafe { msg_send![super(this), initWithFrame: NSRect::ZERO] };
        this.setWantsLayer(true);
        this
    }

    /// The expanded, visible screen under `point` (in the superview's coordinates, as `hitTest:`
    /// is given it), the one in front if there are several.
    fn expanded_screen_at(&self, point: NSPoint) -> Option<Retained<NSView>> {
        if self.isHidden() {
            return None;
        }
        // SAFETY: the superview is only used here, while the view tree is not being changed.
        let superview = unsafe { self.superview() };
        let point = self.convertPoint_fromView(point, superview.as_deref());
        self.subviews().to_vec().into_iter().rev().find(|view| {
            view.downcast_ref::<ScreenView>().is_some_and(|screen| screen.takes_pointer()) && contains(view.frame(), point)
        })
    }

    /// Every screen on the stage.
    fn screens(&self) -> Vec<Retained<ScreenView>> {
        self.subviews().to_vec().into_iter().filter_map(|view| view.downcast::<ScreenView>().ok()).collect()
    }

    fn moved_to_window(&self) {
        let center = NSNotificationCenter::defaultCenter();
        // SAFETY: removing an observer needs nothing of it but that it is an object.
        unsafe { center.removeObserver(self) };
        let Some(window) = self.window() else {
            self.drop_link();
            return;
        };
        // Frames are put up in step with the refreshes of whichever screen this window is on.
        self.make_link();
        // Moving to another screen can change both the pixel density and the refresh rate.
        // SAFETY: the two names are AppKit's constants.
        let names = unsafe { [NSWindowDidChangeBackingPropertiesNotification, NSWindowDidChangeScreenNotification] };
        for name in names {
            // SAFETY: this class implements `windowDisplayChanged:` taking the notification, and
            // the registration is removed when the view leaves the window or its stage is dropped.
            unsafe { center.addObserver_selector_name_object(self, sel!(windowDisplayChanged:), Some(name), Some(&window)) };
        }
        self.tell_display_fps();
    }

    fn window_display_changed(&self, note: &NSNotification) {
        // SAFETY: the name is AppKit's constant.
        if note.name().isEqualToString(unsafe { NSWindowDidChangeScreenNotification }) {
            // A view's link follows its window from screen to screen by itself; it is made again
            // all the same, so that nothing of the screen it was first on stays with it.
            self.make_link();
        } else {
            self.follow_every_refresh();
        }
        self.tell_display_fps();
    }

    fn display_fps(&self) -> usize {
        display_fps(self.window().as_deref(), self.mtm())
    }

    fn tell_display_fps(&self) {
        if let Some(clock) = self.ivars().clock.get() {
            (clock.set_display_fps)(self.display_fps());
        }
    }

    fn make_link(&self) {
        self.drop_link();
        let target = RefreshTarget::new(self.mtm(), self.ivars().clock.clone());
        // SAFETY: the target implements `refreshed:`, which takes the link.
        let link = unsafe { self.displayLinkWithTarget_selector(&target, sel!(refreshed:)) };
        // SAFETY: this is the main thread, adding to its own run loop; the mode is Foundation's constant.
        unsafe { link.addToRunLoop_forMode(&NSRunLoop::mainRunLoop(), NSRunLoopCommonModes) };
        *self.ivars().refresh_link.borrow_mut() = Some(link);
        self.follow_every_refresh();
        self.pause_link();
    }

    fn drop_link(&self) {
        if let Some(link) = self.ivars().refresh_link.borrow_mut().take() {
            link.invalidate();
        }
    }

    /// The link is to tell of every refresh the screen makes, not of as many as the system
    /// thinks a view might like to draw at (which on a ProMotion display can be fewer).
    fn follow_every_refresh(&self) {
        let fps = self.display_fps() as f32;
        if let Some(link) = self.ivars().refresh_link.borrow().as_ref() {
            link.setPreferredFrameRateRange(CAFrameRateRange::new(fps, fps, fps));
        }
    }

    /// Nothing is shown while the stage is hidden, so nobody needs telling of refreshes.
    fn pause_link(&self) {
        if let Some(link) = self.ivars().refresh_link.borrow().as_ref() {
            link.setPaused(self.isHiddenOrHasHiddenAncestor());
        }
    }
}

/// A view covering a window's content, above everything else in it, on which screens are placed.
/// It is see-through and lets through every click that is not on an expanded screen. It also
/// tells the presenter of every refresh of the display the window is on.
pub struct Stage {
    view: Retained<StageView>,
}

impl Stage {
    /// Lay a stage over `ns_window`'s content view.
    ///
    /// # Safety
    /// `ns_window` must be a valid `NSWindow *` that outlives the stage, and this must be the
    /// main thread.
    pub unsafe fn attach(ns_window: *mut c_void, presenter: Arc<FramePresenter>) -> Stage {
        let refreshes = presenter.clone();
        // SAFETY: the caller's promise is the one `attach_with` asks for.
        unsafe {
            Self::attach_with(ns_window, move |timestamp, target| refreshes.refresh(timestamp, target), move |fps| presenter.set_display_fps(fps))
        }
    }

    /// As [`attach`](Self::attach), with what the presenter is told given as two plain functions:
    /// `refresh(timestamp, target)` on every refresh of the display (a display link's two times),
    /// and `set_display_fps` whenever the display the window is on changes, and once at the start.
    ///
    /// # Safety
    /// As for [`attach`](Self::attach).
    #[doc(hidden)]
    pub unsafe fn attach_with(ns_window: *mut c_void, refresh: impl Fn(f64, f64) + 'static, set_display_fps: impl Fn(usize) + 'static) -> Stage {
        let mtm = MainThreadMarker::new().expect("a stage is made on the main thread");
        // SAFETY: the caller promises a valid NSWindow that outlives the stage.
        let window = unsafe { &*ns_window.cast::<NSWindow>() };
        let view = StageView::new(mtm, DisplayClock { refresh: Box::new(refresh), set_display_fps: Box::new(set_display_fps) });
        match window.contentView() {
            Some(content) => {
                view.setFrame(content.bounds());
                view.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable);
                content.addSubview(&view); // in front of what is there
            }
            None => remotemac_core::error!("view: the window has no content view to lay a stage over"),
        }
        Stage { view }
    }

    /// Hide every screen at once (the page that shows them is not on screen), or show them again.
    pub fn set_hidden(&self, hidden: bool) {
        if hidden {
            // Before the stage goes: AppKit would hand the keyboard to whichever view is next.
            for screen in self.view.screens() {
                screen.give_keyboard_back();
            }
        }
        self.view.setHidden(hidden);
    }

    pub fn is_hidden(&self) -> bool {
        self.view.isHidden()
    }

    /// A new screen showing `layer` (a [`Surface`](crate::presenter::Surface)'s). Hidden, a
    /// tile, and nowhere until it is told otherwise.
    pub fn add_screen(&self, layer: &CALayer, handlers: ScreenHandlers) -> Screen {
        let number = self.view.ivars().screens_added.get();
        self.view.ivars().screens_added.set(number + 1);
        let view = ScreenView::new(self.view.mtm(), number, layer, handlers);
        view.setHidden(true);
        self.view.addSubview(&view);
        // Behind the expanded ones, like every tile.
        view.restack();
        Screen { view }
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        self.view.drop_link();
        // SAFETY: removing an observer needs nothing of it but that it is an object.
        unsafe { NSNotificationCenter::defaultCenter().removeObserver(&self.view) };
        self.view.removeFromSuperview();
        self.view.ivars().clock.let_go();
    }
}

// MARK: A screen

struct ScreenIvars {
    /// Which of its stage's screens this is, counting from the first: tiles lie in that order.
    number: u64,
    handlers: Kept<ScreenHandlers>,
    /// The layer the picture is drawn into.
    picture: Retained<CALayer>,
    video_rect: Cell<NSRect>,
    pointer: Cell<Pointer>,
    /// The cursors the host has sent, by the id it gave them.
    cursors: RefCell<HashMap<u64, Retained<NSCursor>>>,
    tracking_area: RefCell<Option<Retained<NSTrackingArea>>>,
    key_monitor: RefCell<Option<Retained<AnyObject>>>,
    /// Counts the viewport reports asked for: one that is waiting goes ahead only if none was
    /// asked for after it.
    resize_debounce: Cell<u64>,
    stream_aspect: Cell<f64>,
    stream_pixels: Cell<(f64, f64)>,
    did_report: Cell<bool>,
    /// The modifiers the remote Mac has been told are down.
    modifier_flags: Cell<u32>,
    system_key_tap: OnceCell<SystemKeyTap>,
    system_key_mode: Cell<SystemKeyMode>,
    mode: Cell<ScreenMode>,
    sends_input: Cell<bool>,
    /// Whether this view is its window's first responder (kept by `becomeFirstResponder` and
    /// `resignFirstResponder`, during which the window itself does not say yet).
    has_focus: Cell<bool>,
    /// Who had the keyboard before this screen took it.
    previous_responder: RefCell<Option<Weak<NSResponder>>>,
    /// The ⎋ of a ⌃⌥⎋ that was acted on is still down (see `escape_step`).
    escape_held: Cell<bool>,
}

define_class!(
    // SAFETY: NSView may be subclassed; the methods overridden keep its rules, and this type
    // does not implement `Drop`.
    #[unsafe(super(NSView, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = ScreenIvars]
    struct ScreenView;

    impl ScreenView {
        // MARK: Layout

        // Not flipped, whatever the stage is: the picture's place and the pointer's position are
        // worked out with y pointing up, as in the app this comes from.
        #[unsafe(method(isFlipped))]
        fn objc_is_flipped(&self) -> bool {
            false
        }

        #[unsafe(method(acceptsFirstResponder))]
        fn objc_accepts_first_responder(&self) -> bool {
            self.ivars().mode.get() == ScreenMode::Expanded
        }

        #[unsafe(method(acceptsFirstMouse:))]
        fn objc_accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool {
            true
        }

        #[unsafe(method(isOpaque))]
        fn objc_is_opaque(&self) -> bool {
            true
        }

        #[unsafe(method(layout))]
        fn objc_layout(&self) {
            // SAFETY: NSView implements `layout`, which takes and returns nothing.
            let _: () = unsafe { msg_send![super(self), layout] };
            self.entered((), |view| {
                view.layout_video();
                view.schedule_viewport_update();
            });
        }

        #[unsafe(method(viewDidEndLiveResize))]
        fn objc_view_did_end_live_resize(&self) {
            // SAFETY: NSView implements `viewDidEndLiveResize`, which takes and returns nothing.
            let _: () = unsafe { msg_send![super(self), viewDidEndLiveResize] };
            self.entered((), |view| view.schedule_viewport_update());
        }

        #[unsafe(method(viewDidMoveToWindow))]
        fn objc_view_did_move_to_window(&self) {
            // SAFETY: NSView implements `viewDidMoveToWindow`, which takes and returns nothing.
            let _: () = unsafe { msg_send![super(self), viewDidMoveToWindow] };
            self.entered((), |view| view.moved_to_window());
        }

        #[unsafe(method(viewDidHide))]
        fn objc_view_did_hide(&self) {
            // SAFETY: NSView implements `viewDidHide`, which takes and returns nothing.
            let _: () = unsafe { msg_send![super(self), viewDidHide] };
            self.entered((), |view| {
                // A screen nobody sees keeps nothing: not the keyboard, not the system's shortcuts.
                view.give_keyboard_back();
                view.update_system_key_tap();
            });
        }

        #[unsafe(method(viewDidUnhide))]
        fn objc_view_did_unhide(&self) {
            // SAFETY: NSView implements `viewDidUnhide`, which takes and returns nothing.
            let _: () = unsafe { msg_send![super(self), viewDidUnhide] };
            self.entered((), |view| {
                // An expanded screen that comes into view is the one being worked on.
                if view.ivars().mode.get() == ScreenMode::Expanded {
                    view.take_keyboard();
                }
                view.update_system_key_tap();
            });
        }

        #[unsafe(method(windowStateChanged:))]
        fn objc_window_state_changed(&self, note: &NSNotification) {
            self.entered((), |view| view.window_state_changed(note));
        }

        #[unsafe(method(becomeFirstResponder))]
        fn objc_become_first_responder(&self) -> bool {
            // SAFETY: NSResponder implements `becomeFirstResponder`, which returns a BOOL.
            let became: bool = unsafe { msg_send![super(self), becomeFirstResponder] };
            if became {
                self.entered((), |view| {
                    view.ivars().has_focus.set(true);
                    view.update_system_key_tap();
                });
            }
            became
        }

        #[unsafe(method(resignFirstResponder))]
        fn objc_resign_first_responder(&self) -> bool {
            // SAFETY: NSResponder implements `resignFirstResponder`, which returns a BOOL.
            let resigned: bool = unsafe { msg_send![super(self), resignFirstResponder] };
            if resigned {
                self.entered((), |view| {
                    view.ivars().has_focus.set(false);
                    // The keyboard goes elsewhere mid-chord just as it does when the window stops
                    // being key: the key-up will not arrive here.
                    view.release_modifiers();
                    view.update_system_key_tap();
                });
            }
            resigned
        }

        // MARK: Cursor

        #[unsafe(method(resetCursorRects))]
        fn objc_reset_cursor_rects(&self) {
            guarded((), || {
                if self.ivars().mode.get() == ScreenMode::Expanded {
                    self.addCursorRect_cursor(self.ivars().video_rect.get(), &self.cursor_to_show());
                }
            });
        }

        #[unsafe(method(updateTrackingAreas))]
        fn objc_update_tracking_areas(&self) {
            // SAFETY: NSView implements `updateTrackingAreas`, which takes and returns nothing.
            let _: () = unsafe { msg_send![super(self), updateTrackingAreas] };
            guarded((), || self.remake_tracking_area());
        }

        // MARK: Pointer

        #[unsafe(method(mouseMoved:))]
        fn objc_mouse_moved(&self, event: &NSEvent) {
            self.entered((), |view| view.hovered(event));
        }

        #[unsafe(method(mouseDragged:))]
        fn objc_mouse_dragged(&self, event: &NSEvent) {
            self.entered((), |view| view.moved(event));
        }

        #[unsafe(method(rightMouseDragged:))]
        fn objc_right_mouse_dragged(&self, event: &NSEvent) {
            self.entered((), |view| view.moved(event));
        }

        #[unsafe(method(otherMouseDragged:))]
        fn objc_other_mouse_dragged(&self, event: &NSEvent) {
            self.entered((), |view| view.moved(event));
        }

        #[unsafe(method(mouseDown:))]
        fn objc_mouse_down(&self, event: &NSEvent) {
            self.entered((), |view| view.button(event, 0, true));
        }

        #[unsafe(method(mouseUp:))]
        fn objc_mouse_up(&self, event: &NSEvent) {
            self.entered((), |view| view.button(event, 0, false));
        }

        #[unsafe(method(rightMouseDown:))]
        fn objc_right_mouse_down(&self, event: &NSEvent) {
            self.entered((), |view| view.button(event, 1, true));
        }

        #[unsafe(method(rightMouseUp:))]
        fn objc_right_mouse_up(&self, event: &NSEvent) {
            self.entered((), |view| view.button(event, 1, false));
        }

        #[unsafe(method(otherMouseDown:))]
        fn objc_other_mouse_down(&self, event: &NSEvent) {
            self.entered((), |view| view.button(event, event.buttonNumber().clamp(0, 255) as u8, true));
        }

        #[unsafe(method(otherMouseUp:))]
        fn objc_other_mouse_up(&self, event: &NSEvent) {
            self.entered((), |view| view.button(event, event.buttonNumber().clamp(0, 255) as u8, false));
        }

        #[unsafe(method(scrollWheel:))]
        fn objc_scroll_wheel(&self, event: &NSEvent) {
            self.entered((), |view| view.scrolled(event));
        }

        #[unsafe(method(magnifyWithEvent:))]
        fn objc_magnify(&self, event: &NSEvent) {
            self.entered((), |view| view.send(InputEvent::Magnify { delta: event.magnification() as f32, phase: event.phase().0 as u8 }));
        }

        // MARK: Keyboard

        // Fallbacks in case an event reaches the responder chain without passing the monitor.
        #[unsafe(method(keyDown:))]
        fn objc_key_down(&self, event: &NSEvent) {
            self.entered((), |view| view.key_from_responder_chain(event));
        }

        #[unsafe(method(keyUp:))]
        fn objc_key_up(&self, event: &NSEvent) {
            self.entered((), |view| view.key_from_responder_chain(event));
        }

        #[unsafe(method(flagsChanged:))]
        fn objc_flags_changed(&self, event: &NSEvent) {
            self.entered((), |view| view.key_from_responder_chain(event));
        }
    }
);

impl ScreenView {
    fn new(mtm: MainThreadMarker, number: u64, picture: &CALayer, handlers: ScreenHandlers) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(ScreenIvars {
            number,
            handlers: Kept::new(handlers),
            picture: picture.retain(),
            video_rect: Cell::new(NSRect::ZERO),
            pointer: Cell::new(Pointer::default()),
            cursors: RefCell::new(HashMap::new()),
            tracking_area: RefCell::new(None),
            key_monitor: RefCell::new(None),
            resize_debounce: Cell::new(0),
            stream_aspect: Cell::new(16.0 / 9.0),
            stream_pixels: Cell::new((0.0, 0.0)),
            did_report: Cell::new(false),
            modifier_flags: Cell::new(0),
            system_key_tap: OnceCell::new(),
            system_key_mode: Cell::new(SystemKeyMode::FullScreenOnly),
            mode: Cell::new(ScreenMode::Tile),
            sends_input: Cell::new(false),
            has_focus: Cell::new(false),
            previous_responder: RefCell::new(None),
            escape_held: Cell::new(false),
        });
        // SAFETY: `initWithFrame:` is NSView's designated initialiser.
        let this: Retained<Self> = unsafe { msg_send![super(this), initWithFrame: NSRect::ZERO] };
        this.setWantsLayer(true);
        if let Some(layer) = this.layer() {
            layer.setBackgroundColor(Some(&NSColor::blackColor().CGColor()));
            layer.setMasksToBounds(true);
            layer.addSublayer(picture);
        }
        this
    }

    /// Do what a message from AppKit asks for. The view is kept until it is done (a handler may
    /// well drop its `Screen`), and a panic goes no further.
    fn entered<R>(&self, fallback: R, work: impl FnOnce(&Self) -> R) -> R {
        let kept = self.retain();
        guarded(fallback, || work(&kept))
    }

    /// Whether clicks, scrolling and the pointer over it are this screen's.
    fn takes_pointer(&self) -> bool {
        self.ivars().mode.get() == ScreenMode::Expanded && !self.isHidden()
    }

    fn is_first_responder(&self, window: &NSWindow) -> bool {
        window.firstResponder().is_some_and(|responder| same(&responder, self))
    }

    /// Whether what is typed in `window` is this screen's.
    fn has_keyboard(&self, window: &NSWindow) -> bool {
        self.ivars().mode.get() == ScreenMode::Expanded
            && window.isKeyWindow()
            && self.is_first_responder(window)
            && !self.isHiddenOrHasHiddenAncestor()
    }

    // MARK: Layout

    fn pointer_is_inside(&self) -> bool {
        let Some(window) = self.window() else { return false };
        self.takes_pointer()
            && contains(self.ivars().video_rect.get(), self.convertPoint_fromView(window.mouseLocationOutsideOfEventStream(), None))
            && window.isKeyWindow()
    }

    fn backing_scale_factor(&self) -> f64 {
        match self.window() {
            Some(window) => window.backingScaleFactor(),
            None => NSScreen::mainScreen(self.mtm()).map_or(2.0, |screen| screen.backingScaleFactor()),
        }
    }

    fn layout_video(&self) {
        let ivars = self.ivars();
        let fitted = fit_picture(rect_of(self.bounds()), ivars.stream_aspect.get(), ivars.stream_pixels.get(), self.backing_scale_factor());
        let Some(rect) = fitted.map(ns_rect) else { return };
        if rect == ivars.video_rect.get() && ivars.picture.frame() == rect {
            return;
        }
        ivars.video_rect.set(rect);
        CATransaction::begin();
        CATransaction::setDisableActions(true); // no implicit animation: the picture must track the view exactly
        ivars.picture.setFrame(rect);
        CATransaction::commit();
        if let Some(window) = self.window() {
            window.invalidateCursorRectsForView(self);
        }
    }

    /// The room there is for the picture now, at this display's backing scale.
    fn viewport(&self) -> Option<Viewport> {
        let window = self.window()?;
        let bounds = self.bounds();
        if !(bounds.size.width > 0.0 && bounds.size.height > 0.0) {
            return None;
        }
        Some(viewport_for(bounds.size.width, bounds.size.height, window.backingScaleFactor(), display_fps(Some(&window), self.mtm())))
    }

    fn report_viewport(&self) {
        if let (Some(viewport), Some(handlers)) = (self.viewport(), self.ivars().handlers.get()) {
            (handlers.on_viewport)(viewport);
        }
    }

    fn schedule_viewport_update(&self) {
        let bounds = self.bounds();
        if self.window().is_none() || !(bounds.size.width > 32.0 && bounds.size.height > 32.0) {
            return;
        }
        let ivars = self.ivars();
        if !ivars.did_report.get() {
            // First real size: say so now, so the host streams at the right resolution from frame one.
            ivars.did_report.set(true);
            self.report_viewport();
            return;
        }
        let turn = ivars.resize_debounce.get().wrapping_add(1);
        ivars.resize_debounce.set(turn); // whatever was waiting is called off
        let view = MainThreadBound::new(Weak::new(self), self.mtm());
        // While a live resize is in progress don't have the remote encoder rebuilt on every step.
        let delay = Duration::from_secs_f64(if self.inLiveResize() { 0.35 } else { 0.15 });
        let when = DispatchTime::try_from(delay).unwrap_or(DispatchTime::NOW);
        let _ = DispatchQueue::main().after(when, move || {
            // The main queue runs on the main thread.
            let Some(mtm) = MainThreadMarker::new() else { return };
            let Some(view) = view.get(mtm).load() else { return };
            guarded((), || {
                if view.ivars().resize_debounce.get() == turn {
                    view.report_viewport();
                }
            });
        });
    }

    fn moved_to_window(&self) {
        let ivars = self.ivars();
        self.remove_key_monitor();
        let center = NSNotificationCenter::defaultCenter();
        // SAFETY: removing an observer needs nothing of it but that it is an object.
        unsafe { center.removeObserver(self) };
        ivars.has_focus.set(false);
        let Some(window) = self.window() else {
            self.stop_system_key_tap();
            return;
        };
        if ivars.mode.get() == ScreenMode::Expanded {
            self.take_keyboard();
        }
        // Everything the app would otherwise act on (⌘Q, ⌘W, ⌘H, menu shortcuts…) goes to the
        // remote Mac while this view has keyboard focus.
        let view = Weak::new(self);
        let monitor = RcBlock::new(move |event: NonNull<NSEvent>| -> *mut NSEvent {
            let Some(view) = view.load() else { return event.as_ptr() };
            // SAFETY: AppKit hands a monitor an event that lives at least as long as the call.
            let taken = guarded(false, || view.monitored_key(unsafe { event.as_ref() }));
            if taken { std::ptr::null_mut() } else { event.as_ptr() }
        });
        let mask = NSEventMask::KeyDown | NSEventMask::KeyUp | NSEventMask::FlagsChanged;
        // SAFETY: the block returns the event it was given or null.
        *ivars.key_monitor.borrow_mut() = unsafe { NSEvent::addLocalMonitorForEventsMatchingMask_handler(mask, &monitor) };
        // SAFETY: the names are AppKit's constants.
        let names = unsafe {
            [
                NSWindowDidBecomeKeyNotification,
                NSWindowDidResignKeyNotification,
                NSWindowDidEnterFullScreenNotification,
                NSWindowDidExitFullScreenNotification,
                // Moving to another screen can change both the pixel density and the refresh rate.
                NSWindowDidChangeBackingPropertiesNotification,
                NSWindowDidChangeScreenNotification,
            ]
        };
        for name in names {
            // SAFETY: this class implements `windowStateChanged:` taking the notification, and
            // the registration is removed when the view leaves the window or its screen is dropped.
            unsafe { center.addObserver_selector_name_object(self, sel!(windowStateChanged:), Some(name), Some(&window)) };
        }
        self.schedule_viewport_update();
        self.update_system_key_tap();
    }

    fn remove_key_monitor(&self) {
        if let Some(monitor) = self.ivars().key_monitor.borrow_mut().take() {
            // SAFETY: it is what `addLocalMonitorForEvents` returned, removed once.
            unsafe { NSEvent::removeMonitor(&monitor) };
        }
    }

    fn window_state_changed(&self, note: &NSNotification) {
        let name = note.name();
        // SAFETY: the names are AppKit's constants.
        let (resign_key, backing, screen) =
            unsafe { (NSWindowDidResignKeyNotification, NSWindowDidChangeBackingPropertiesNotification, NSWindowDidChangeScreenNotification) };
        if name.isEqualToString(resign_key) {
            self.release_modifiers();
            self.ivars().escape_held.set(false); // its release will not be seen here either
        }
        if name.isEqualToString(backing) || name.isEqualToString(screen) {
            self.setNeedsLayout(true); // the pixel-exact placement depends on the backing scale
            self.schedule_viewport_update();
        }
        self.update_system_key_tap();
    }

    // MARK: Modes and the keyboard

    fn set_mode(&self, mode: ScreenMode) {
        let ivars = self.ivars();
        match mode {
            ScreenMode::Expanded => {
                ivars.mode.set(mode);
                self.restack();
                self.pointer_tracking_changed();
                self.take_keyboard();
            }
            ScreenMode::Tile => {
                // While it still sends: once it is a tile nothing more goes to the remote Mac.
                self.release_modifiers();
                ivars.mode.set(mode);
                self.stop_system_key_tap();
                self.give_keyboard_back();
                self.restack();
                self.pointer_tracking_changed();
            }
        }
        self.update_system_key_tap();
    }

    /// Put the stage's screens in order: an expanded one is drawn in front of the tiles, which
    /// is where the stage's hit test already has it.
    fn restack(&self) {
        // SAFETY: the superview is only used here, while the view tree is not being changed.
        if let Some(stage) = unsafe { self.superview() } {
            // SAFETY: `stacking` orders any two views consistently and uses no context.
            unsafe { stage.sortSubviewsUsingFunction_context(stacking, std::ptr::null_mut()) };
        }
    }

    /// Cursor rects and the tracking area are an expanded screen's only.
    fn pointer_tracking_changed(&self) {
        self.remake_tracking_area();
        if let Some(window) = self.window() {
            window.invalidateCursorRectsForView(self);
        }
    }

    fn remember_first_responder(&self, window: &NSWindow) {
        if let Some(current) = window.firstResponder()
            && !same(&current, self)
        {
            *self.ivars().previous_responder.borrow_mut() = Some(Weak::from_retained(&current));
        }
    }

    /// Become the window's first responder, remembering who was. Only a screen that is expanded
    /// and can be seen does.
    fn take_keyboard(&self) {
        let Some(window) = self.window() else { return };
        if self.ivars().mode.get() != ScreenMode::Expanded || self.isHiddenOrHasHiddenAncestor() {
            return;
        }
        window.setAcceptsMouseMovedEvents(true);
        self.remember_first_responder(&window);
        window.makeFirstResponder(Some(self));
    }

    /// Hand first-responder status back to whoever had it, if this screen still has it.
    fn give_keyboard_back(&self) {
        let previous = self.ivars().previous_responder.borrow_mut().take().and_then(|responder| responder.load());
        let Some(window) = self.window() else { return };
        if !self.is_first_responder(&window) {
            return;
        }
        // A view that has left the window since cannot have the keyboard: the window takes it.
        let previous = previous.filter(|responder| {
            responder.downcast_ref::<NSView>().is_none_or(|view| view.window().is_some_and(|theirs| same(&theirs, &window)))
        });
        window.makeFirstResponder(previous.as_deref());
    }

    /// When focus leaves mid-chord (⌘Tab away, say), the key-up never arrives here. Tell the
    /// host the modifiers are up so it isn't left with a stuck ⌘.
    fn release_modifiers(&self) {
        let held = modifier_keys_held(self.ivars().modifier_flags.get());
        if held.is_empty() {
            return;
        }
        self.ivars().modifier_flags.set(0);
        for code in held {
            self.send(InputEvent::FlagsChanged { code, modifiers: 0 });
        }
    }

    // MARK: Cursor

    fn cursor_to_show(&self) -> Retained<NSCursor> {
        let ivars = self.ivars();
        match ivars.pointer.get().looks() {
            PointerLooks::Hidden => TRANSPARENT_CURSOR.with(|cursor| cursor.clone()),
            PointerLooks::Arrow => NSCursor::arrowCursor(),
            PointerLooks::Shape(id) => ivars.cursors.borrow().get(&id).cloned().unwrap_or_else(NSCursor::arrowCursor),
        }
    }

    /// What the pointer is to look like over the picture, from now on.
    fn pointer_changed(&self, pointer: Pointer) {
        if self.ivars().pointer.replace(pointer) != pointer {
            self.show_pointer();
        }
    }

    /// Have the pointer look as it is to, now.
    fn show_pointer(&self) {
        if let Some(window) = self.window() {
            window.invalidateCursorRectsForView(self);
        }
        // Cursor rects are only looked at again when the mouse next moves; change it now if the
        // pointer is over the picture.
        if self.pointer_is_inside() {
            self.cursor_to_show().set();
        }
    }

    /// The pointer moved over the picture: it is the one this screen shows, whatever else in
    /// the window has had a say since it came in. (A cursor rect is only acted on as the
    /// pointer crosses its edge, and a web view under or beside this screen sets the pointer
    /// for what it takes to be under it whenever it sees fit.)
    fn keep_pointer(&self, point: NSPoint) {
        if !self.takes_pointer() || !contains(self.ivars().video_rect.get(), point) {
            return;
        }
        let wanted = self.cursor_to_show();
        if Retained::as_ptr(&NSCursor::currentCursor()) != Retained::as_ptr(&wanted) {
            wanted.set();
        }
    }

    fn remake_tracking_area(&self) {
        let ivars = self.ivars();
        if let Some(area) = ivars.tracking_area.borrow_mut().take() {
            self.removeTrackingArea(&area);
        }
        if ivars.mode.get() != ScreenMode::Expanded {
            return;
        }
        let options = NSTrackingAreaOptions::MouseMoved
            | NSTrackingAreaOptions::ActiveInKeyWindow
            | NSTrackingAreaOptions::InVisibleRect
            | NSTrackingAreaOptions::MouseEnteredAndExited;
        // SAFETY: the owner is a view, which takes the mouse messages a tracking area sends; no user info.
        let area = unsafe { NSTrackingArea::initWithRect_options_owner_userInfo(NSTrackingArea::alloc(), NSRect::ZERO, options, Some(self), None) };
        self.addTrackingArea(&area);
        *ivars.tracking_area.borrow_mut() = Some(area);
    }

    // MARK: Pointer

    /// Pass something on to the remote Mac, if this screen is one that does.
    fn send(&self, event: InputEvent) {
        let ivars = self.ivars();
        if ivars.mode.get() == ScreenMode::Expanded
            && ivars.sends_input.get()
            && let Some(handlers) = ivars.handlers.get()
        {
            (handlers.on_input)(event);
        }
    }

    /// Where a point of the window is on the remote screen.
    fn normalized(&self, location_in_window: NSPoint) -> (f32, f32) {
        let point = self.convertPoint_fromView(location_in_window, None);
        normalize(point.x, point.y, rect_of(self.ivars().video_rect.get()))
    }

    /// The pointer moving with no button down. The view that has the keyboard is told of this
    /// wherever in the window the pointer is, and a screen need not fill its window: only what
    /// is over this screen is the remote Mac's. (A drag that began here is, wherever it goes.)
    fn hovered(&self, event: &NSEvent) {
        let point = self.convertPoint_fromView(event.locationInWindow(), None);
        let bounds = self.bounds();
        let inside = point.x >= bounds.origin.x
            && point.x <= bounds.origin.x + bounds.size.width
            && point.y >= bounds.origin.y
            && point.y <= bounds.origin.y + bounds.size.height;
        if inside {
            self.keep_pointer(point);
            self.moved(event);
        }
    }

    fn moved(&self, event: &NSEvent) {
        if is_ours(event.CGEvent().as_deref()) {
            return;
        }
        let (x, y) = self.normalized(event.locationInWindow());
        self.send(InputEvent::MouseMove { x, y, dx: event.deltaX() as f32, dy: event.deltaY() as f32 });
    }

    fn button(&self, event: &NSEvent, number: u8, down: bool) {
        if self.ivars().mode.get() != ScreenMode::Expanded || is_ours(event.CGEvent().as_deref()) {
            return;
        }
        if down && let Some(window) = self.window() {
            self.remember_first_responder(&window);
            window.makeFirstResponder(Some(self));
        }
        let (x, y) = self.normalized(event.locationInWindow());
        self.send(InputEvent::MouseButton {
            button: number,
            down,
            x,
            y,
            click_count: event.clickCount().clamp(0, 255) as u8,
            modifiers: modifiers(event),
        });
    }

    fn scrolled(&self, event: &NSEvent) {
        let cg = event.CGEvent();
        if is_ours(cg.as_deref()) {
            return;
        }
        let (x, y) = self.normalized(event.locationInWindow());
        // Use the Core Graphics phase values directly: they are what the host will post.
        let field = |field| cg.as_deref().map_or(0, |cg| CGEvent::integer_value_field(Some(cg), field)) as u8;
        self.send(InputEvent::Scroll {
            dx: event.scrollingDeltaX() as f32,
            dy: event.scrollingDeltaY() as f32,
            phase: field(CGEventField::ScrollWheelEventScrollPhase),
            momentum_phase: field(CGEventField::ScrollWheelEventMomentumPhase),
            continuous: event.hasPreciseScrollingDeltas(),
            x,
            y,
            modifiers: modifiers(event),
        });
    }

    // MARK: Keyboard

    /// A key event the app is about to act on. True if it was taken: nobody else gets it.
    fn monitored_key(&self, event: &NSEvent) -> bool {
        // Every screen in the window is asked about every key: a tile has nothing to look at,
        // unless it is waiting for the ⎋ of its ⌃⌥⎋ to come up.
        if self.ivars().mode.get() != ScreenMode::Expanded && !self.ivars().escape_held.get() {
            return false;
        }
        let Some(window) = self.window() else { return false };
        if !event.window(self.mtm()).is_some_and(|theirs| same(&theirs, &window)) || is_ours(event.CGEvent().as_deref()) {
            return false;
        }
        let has_keyboard = self.has_keyboard(&window);
        if self.is_way_out(event, has_keyboard) {
            return true;
        }
        if !has_keyboard || !self.ivars().sends_input.get() {
            return false;
        }
        self.forward_key(event);
        true
    }

    fn key_from_responder_chain(&self, event: &NSEvent) {
        if is_ours(event.CGEvent().as_deref()) {
            return;
        }
        let has_keyboard = self.window().is_some_and(|window| self.has_keyboard(&window));
        if !self.is_way_out(event, has_keyboard) {
            self.forward_key(event);
        }
    }

    /// ⌃⌥⎋ is not for the remote Mac: the press asks for the way out, once, and neither it nor
    /// its release goes anywhere else. True if `event` was part of one.
    fn is_way_out(&self, event: &NSEvent, has_keyboard: bool) -> bool {
        let kind = event.r#type();
        if kind != NSEventType::KeyDown && kind != NSEventType::KeyUp {
            return false;
        }
        let down = kind == NSEventType::KeyDown;
        self.way_out(event.keyCode(), down, down && event.isARepeat(), modifiers(event), has_keyboard)
    }

    fn way_out(&self, code: u16, down: bool, is_repeat: bool, modifiers: u32, has_keyboard: bool) -> bool {
        let ivars = self.ivars();
        let (verdict, held) = escape_step(ivars.escape_held.get(), code, down, is_repeat, modifiers, has_keyboard);
        ivars.escape_held.set(held);
        match verdict {
            KeyVerdict::Minimize => {
                // Control and Option went to the remote Mac as they were pressed: becoming a
                // tile again lets go of them there.
                if let Some(handlers) = ivars.handlers.get() {
                    (handlers.on_minimize)();
                }
                true
            }
            KeyVerdict::Swallow => true,
            KeyVerdict::Pass => false,
        }
    }

    fn forward_key(&self, event: &NSEvent) {
        if is_ours(event.CGEvent().as_deref()) {
            return;
        }
        let kind = event.r#type();
        if kind == NSEventType::KeyDown {
            self.send(InputEvent::Key { code: event.keyCode(), down: true, is_repeat: event.isARepeat(), modifiers: modifiers(event) });
        } else if kind == NSEventType::KeyUp {
            self.send(InputEvent::Key { code: event.keyCode(), down: false, is_repeat: false, modifiers: modifiers(event) });
        } else if kind == NSEventType::FlagsChanged {
            self.ivars().modifier_flags.set(modifiers(event));
            self.send(InputEvent::FlagsChanged { code: event.keyCode(), modifiers: modifiers(event) });
        }
    }

    // MARK: System shortcuts (⌘Tab, ⌘Space, Mission Control…)

    /// What the system key tap caught: it has kept it from this Mac already.
    fn tapped(&self, event: InputEvent) {
        match event {
            InputEvent::Key { code, down, is_repeat, modifiers } => {
                let has_keyboard = self.window().is_some_and(|window| self.has_keyboard(&window));
                if !self.way_out(code, down, is_repeat, modifiers, has_keyboard) {
                    self.send(event);
                }
            }
            InputEvent::FlagsChanged { modifiers, .. } => {
                // Kept here too, so that what is held can be let go of when focus leaves.
                self.ivars().modifier_flags.set(modifiers);
                self.send(event);
            }
            _ => self.send(event),
        }
    }

    fn stop_system_key_tap(&self) {
        if let Some(tap) = self.ivars().system_key_tap.get() {
            tap.stop();
        }
    }

    fn update_system_key_tap(&self) {
        let ivars = self.ivars();
        let Some(window) = self.window() else {
            self.stop_system_key_tap();
            return;
        };
        let wanted = match ivars.system_key_mode.get() {
            SystemKeyMode::Never => false,
            SystemKeyMode::Always => window.isKeyWindow(),
            SystemKeyMode::FullScreenOnly => window.isKeyWindow() && window.styleMask().contains(NSWindowStyleMask::FullScreen),
        };
        // The tap takes every key on this Mac, so it runs only while they are this screen's.
        let mine = ivars.mode.get() == ScreenMode::Expanded && ivars.has_focus.get() && !self.isHiddenOrHasHiddenAncestor();
        if wanted && mine && ivars.sends_input.get() {
            let tap = ivars.system_key_tap.get_or_init(|| {
                let view = Weak::new(self);
                SystemKeyTap::new(move |event| {
                    if let Some(view) = view.load() {
                        view.tapped(event);
                    }
                })
            });
            tap.start();
        } else {
            self.stop_system_key_tap();
        }
    }

    /// Before the view goes: nothing of it is to stay behind in the window or the app.
    fn retire(&self) {
        self.set_mode(ScreenMode::Tile);
        self.stop_system_key_tap();
        self.remove_key_monitor();
        // SAFETY: removing an observer needs nothing of it but that it is an object.
        unsafe { NSNotificationCenter::defaultCenter().removeObserver(self) };
        let ivars = self.ivars();
        ivars.resize_debounce.set(ivars.resize_debounce.get().wrapping_add(1)); // a report that is waiting is called off
        self.removeFromSuperview();
        // The picture's layer is taken out too, unless somebody has put it elsewhere since.
        if let (Some(parent), Some(layer)) = (ivars.picture.superlayer(), self.layer())
            && same(&parent, &layer)
        {
            ivars.picture.removeFromSuperlayer();
        }
        ivars.handlers.let_go();
    }
}

/// How two of a stage's views lie: tiles in the order they were added, expanded screens in front
/// of them (later in the stage's subviews).
///
/// # Safety
/// For AppKit to call while it sorts subviews, with two live views.
unsafe extern "C-unwind" fn stacking(a: NonNull<NSView>, b: NonNull<NSView>, _context: *mut c_void) -> NSComparisonResult {
    let rank = |view: NonNull<NSView>| {
        // SAFETY: AppKit hands the comparison two of the views it is sorting.
        let view = unsafe { view.as_ref() };
        view.downcast_ref::<ScreenView>().map_or((false, 0), |screen| (screen.ivars().mode.get() == ScreenMode::Expanded, screen.ivars().number))
    };
    guarded(std::cmp::Ordering::Equal, || rank(a).cmp(&rank(b))).into()
}

/// One remote Mac's picture. Dropping it takes it off the stage.
pub struct Screen {
    view: Retained<ScreenView>,
}

impl Screen {
    /// Where it is on the stage: points, from the top-left corner of the window's content — what
    /// a web page laid out over the same window calls its client rectangle. The picture is
    /// fitted inside, keeping its shape.
    pub fn set_frame(&self, frame: Rect) {
        let frame = ns_rect(frame);
        let before = self.view.frame();
        if before == frame {
            return;
        }
        self.view.setFrame(frame);
        if before.size != frame.size {
            self.view.setNeedsLayout(true);
        }
    }

    pub fn set_hidden(&self, hidden: bool) {
        if hidden {
            // Before the view goes: AppKit would hand the keyboard to whichever view is next.
            self.view.give_keyboard_back();
        }
        self.view.setHidden(hidden);
    }

    /// Going to `Expanded` takes the keyboard; going back to `Tile` gives it back to whoever
    /// had it, and lets go of any modifier keys held down on the remote Mac.
    pub fn set_mode(&self, mode: ScreenMode) {
        self.view.set_mode(mode);
    }

    pub fn mode(&self) -> ScreenMode {
        self.view.ivars().mode.get()
    }

    /// Whether what is typed and clicked on it (expanded) is passed to `on_input` at all:
    /// false while not connected, or when only watching.
    pub fn set_sends_input(&self, sends: bool) {
        self.view.ivars().sends_input.set(sends);
        self.view.update_system_key_tap();
    }

    pub fn set_system_key_mode(&self, mode: SystemKeyMode) {
        self.view.ivars().system_key_mode.set(mode);
        self.view.update_system_key_tap();
    }

    /// What is being streamed: sets the picture's shape (the remote display's, not the
    /// stream's) and lets it be shown pixel for pixel when it fits to within a couple of pixels.
    pub fn set_stream(&self, info: &StreamInfo) {
        let ivars = self.view.ivars();
        self.view.pointer_changed(ivars.pointer.get().streamed(info.cursor_in_video));
        let Some((aspect, pixels)) = picture_shape(info) else { return };
        ivars.stream_pixels.set(pixels);
        if (aspect - ivars.stream_aspect.get()).abs() > 0.001 {
            ivars.stream_aspect.set(aspect);
        }
        self.view.layout_video();
    }

    /// The remote pointer's shape changed: the pointer here takes it while over the picture
    /// (unless the host draws the pointer into the picture itself, when the one here is hidden).
    pub fn set_cursor(&self, shape: &CursorShape) {
        let ivars = self.view.ivars();
        if !shape.png.is_empty()
            && let Some(rep) = NSBitmapImageRep::initWithData(NSBitmapImageRep::alloc(), &NSData::with_bytes(&shape.png))
        {
            let size = NSSize::new(f64::from(shape.width), f64::from(shape.height));
            let image = NSImage::initWithSize(NSImage::alloc(), size);
            rep.setSize(size);
            image.addRepresentation(&rep);
            let hot_spot = NSPoint::new(f64::from(shape.hot_x), f64::from(shape.hot_y));
            let mut cursors = ivars.cursors.borrow_mut();
            if cursors.len() >= 200 {
                cursors.clear();
            }
            cursors.insert(shape.id, NSCursor::initWithImage_hotSpot(NSCursor::alloc(), &image, hot_spot));
        }
        let pictured = ivars.cursors.borrow().contains_key(&shape.id);
        ivars.pointer.set(ivars.pointer.get().shaped(shape.id, pictured));
        // (Even if it is the shape it was: the host may have sent the picture of it again.)
        self.view.show_pointer();
    }

    /// The room it has now, if it is in a window and has a size.
    pub fn viewport(&self) -> Option<Viewport> {
        self.view.viewport()
    }

    /// Where a point of the window (its own coordinates, origin bottom-left, as an event's
    /// `locationInWindow`) is on the remote screen: what a click there would be sent as.
    #[doc(hidden)]
    pub fn normalized_in_window(&self, x: f64, y: f64) -> (f32, f32) {
        self.view.normalized(NSPoint::new(x, y))
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        self.view.retire();
    }
}

// MARK: The system key tap

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    /// Whether this process has been given the Accessibility permission. Asks nobody.
    fn AXIsProcessTrusted() -> u8;
}

struct TapState {
    tap: RefCell<Option<CFRetained<CFMachPort>>>,
    source: RefCell<Option<CFRetained<CFRunLoopSource>>>,
    handler: Box<dyn Fn(InputEvent)>,
    /// How many calls of the tap's callback are under way.
    calling: Cell<usize>,
}

/// Intercepts keyboard events before the system acts on them, so that shortcuts macOS normally
/// keeps for itself can be sent to the remote Mac instead. Needs the Accessibility permission on
/// this Mac; without it the tap simply isn't made. Main thread.
pub struct SystemKeyTap {
    state: Rc<TapState>,
}

impl SystemKeyTap {
    pub fn new(handler: impl Fn(InputEvent) + 'static) -> Self {
        Self { state: Rc::new(TapState { tap: RefCell::new(None), source: RefCell::new(None), handler: Box::new(handler), calling: Cell::new(0) }) }
    }

    pub fn is_permitted() -> bool {
        // SAFETY: takes nothing, and only reads this process's standing.
        unsafe { AXIsProcessTrusted() != 0 }
    }

    pub fn is_running(&self) -> bool {
        self.state.tap.borrow().is_some()
    }

    pub fn start(&self) {
        if self.is_running() || !Self::is_permitted() {
            return;
        }
        let mask: CGEventMask = (1 << CGEventType::KeyDown.0) | (1 << CGEventType::KeyUp.0) | (1 << CGEventType::FlagsChanged.0);
        // SAFETY: the callback is `tap_callback`, written for this; what it is given points at
        // `state`, which outlives the tap: the tap is taken down when this is stopped or dropped,
        // and until that is done something holds on to `state` (see `stop`).
        let tap = unsafe {
            CGEvent::tap_create(
                CGEventTapLocation::SessionEventTap,
                CGEventTapPlacement::HeadInsertEventTap,
                CGEventTapOptions::Default,
                mask,
                Some(tap_callback),
                Rc::as_ptr(&self.state).cast_mut().cast(),
            )
        };
        let Some(tap) = tap else { return };
        *self.state.tap.borrow_mut() = Some(tap.clone());
        let source = CFMachPort::new_run_loop_source(None, Some(&tap), 0);
        if let Some(main) = CFRunLoop::main() {
            // SAFETY: the mode is Core Foundation's constant.
            main.add_source(source.as_deref(), unsafe { kCFRunLoopCommonModes });
        }
        *self.state.source.borrow_mut() = source;
        CGEvent::tap_enable(&tap, true);
    }

    pub fn stop(&self) {
        let Some(tap) = self.state.tap.borrow_mut().take() else { return };
        let source = self.state.source.borrow_mut().take();
        if self.state.calling.get() == 0 {
            take_down(&tap, source.as_deref());
            return;
        }
        // Stopped by its own handler: the system is still owed an answer about the event in
        // hand, so the tap is left as it is until the callback has returned. Whatever it is
        // handed before then it lets through.
        let Some(mtm) = MainThreadMarker::new() else {
            take_down(&tap, source.as_deref());
            return;
        };
        let parts = MainThreadBound::new((tap, source, self.state.clone()), mtm);
        DispatchQueue::main().exec_async(move || {
            // The main queue runs on the main thread.
            let Some(mtm) = MainThreadMarker::new() else { return };
            let (tap, source, _state) = parts.into_inner(mtm);
            take_down(&tap, source.as_deref());
        });
    }
}

impl Drop for SystemKeyTap {
    fn drop(&mut self) {
        self.stop();
    }
}

fn take_down(tap: &CFMachPort, source: Option<&CFRunLoopSource>) {
    CGEvent::tap_enable(tap, false);
    if let (Some(source), Some(main)) = (source, CFRunLoop::main()) {
        // SAFETY: the mode is Core Foundation's constant.
        main.remove_source(Some(source), unsafe { kCFRunLoopCommonModes });
    }
    tap.invalidate();
}

/// The tap's callback. Returns the event to let it through, null to keep it from this Mac.
///
/// # Safety
/// For Core Graphics to call, with a `user_info` that is null or points at a live `TapState`
/// whose strong count is at least one.
unsafe extern "C-unwind" fn tap_callback(_proxy: CGEventTapProxy, kind: CGEventType, event: NonNull<CGEvent>, user_info: *mut c_void) -> *mut CGEvent {
    if user_info.is_null() {
        return event.as_ptr();
    }
    let state = user_info.cast_const().cast::<TapState>();
    // SAFETY: `user_info` is the pointer `start` took from an `Rc<TapState>` that is still held
    // (by the `SystemKeyTap`, or by what is waiting to take the tap down). One more hold is taken
    // for as long as this call lasts, since the handler may drop the tap.
    let state = unsafe {
        Rc::increment_strong_count(state);
        Rc::from_raw(state)
    };
    state.calling.set(state.calling.get() + 1);
    let swallowed = guarded(false, || {
        let running = state.tap.borrow().clone();
        if kind == CGEventType::TapDisabledByTimeout || kind == CGEventType::TapDisabledByUserInput {
            if let Some(tap) = running {
                CGEvent::tap_enable(&tap, true);
            }
            return false;
        }
        // SAFETY: Core Graphics hands the callback an event that lives at least as long as the call.
        let event = unsafe { event.as_ref() };
        if running.is_none() || is_ours(Some(event)) {
            return false;
        }
        let code = CGEvent::integer_value_field(Some(event), CGEventField::KeyboardEventKeycode) as u16;
        let flags = CGEvent::flags(Some(event)).0 as u32;
        if kind == CGEventType::KeyDown {
            let is_repeat = CGEvent::integer_value_field(Some(event), CGEventField::KeyboardEventAutorepeat) != 0;
            (state.handler)(InputEvent::Key { code, down: true, is_repeat, modifiers: flags });
        } else if kind == CGEventType::KeyUp {
            (state.handler)(InputEvent::Key { code, down: false, is_repeat: false, modifiers: flags });
        } else if kind == CGEventType::FlagsChanged {
            (state.handler)(InputEvent::FlagsChanged { code, modifiers: flags });
        } else {
            return false;
        }
        true // swallowed: the local system never sees it
    });
    state.calling.set(state.calling.get() - 1);
    if swallowed { std::ptr::null_mut() } else { event.as_ptr() }
}

#[cfg(test)]
mod tests {
    use remotemac_core::VideoCodec;

    use super::*;

    fn near(a: Rect, b: Rect) -> bool {
        (a.x - b.x).abs() < 1e-9 && (a.y - b.y).abs() < 1e-9 && (a.width - b.width).abs() < 1e-9 && (a.height - b.height).abs() < 1e-9
    }

    #[test]
    fn there_is_a_pointer_over_the_picture_whenever_the_host_draws_none() {
        use PointerLooks::*;
        // Before the host has said anything: this Mac's arrow.
        let pointer = Pointer::default();
        assert_eq!(pointer.looks(), Arrow);

        // A tile: the pointer is in the picture, and the one here hidden over it.
        let tile = pointer.streamed(true);
        assert_eq!(tile.looks(), Hidden);
        // Opened up, the host leaves the pointer out of the picture. It may say nothing more of
        // what it looks like for a long while (it says so when it changes): there is one here
        // all the same.
        assert_eq!(tile.streamed(false).looks(), Arrow);

        // What the host says of the shape and of the picture arrive in either order.
        assert_eq!(tile.shaped(7, true).looks(), Hidden);
        assert_eq!(tile.shaped(7, true).streamed(false).looks(), Shape(7));
        assert_eq!(tile.streamed(false).shaped(7, true).looks(), Shape(7));
        // Back to a tile and out again: the shape is the one last heard of.
        assert_eq!(tile.shaped(7, true).streamed(false).streamed(true).shaped(9, true).streamed(false).looks(), Shape(9));

        // A shape there is no picture of here (the host took it to have been sent): an arrow,
        // and not whatever was shown before, nor nothing.
        assert_eq!(pointer.shaped(7, true).shaped(8, false).looks(), Arrow);
        assert_eq!(tile.shaped(8, false).streamed(false).looks(), Arrow);
    }

    #[test]
    fn the_picture_is_fitted_keeping_its_shape() {
        let fit = |w, h, aspect| fit_picture(Rect::new(0.0, 0.0, w, h), aspect, (0.0, 0.0), 2.0).unwrap();
        // The shape of the view: all of it.
        assert!(near(fit(1280.0, 720.0, 16.0 / 9.0), Rect::new(0.0, 0.0, 1280.0, 720.0)));
        // A view that is too tall: bars above and below.
        assert!(near(fit(400.0, 300.0, 1.6), Rect::new(0.0, 25.0, 400.0, 250.0)));
        // A view that is too wide: bars at the sides, on whole points.
        assert!(near(fit(800.0, 300.0, 16.0 / 9.0), Rect::new(134.0, 0.0, 533.0, 300.0)));
        // Halves round away from zero, as Swift's `rounded()` does.
        assert!(near(fit(300.0, 401.0, 1.6), Rect::new(0.0, 107.0, 300.0, 188.0)));
        // No size, no picture.
        assert_eq!(fit_picture(Rect::new(0.0, 0.0, 0.0, 300.0), 1.6, (0.0, 0.0), 2.0), None);
        assert_eq!(fit_picture(Rect::new(0.0, 0.0, 300.0, 0.0), 1.6, (0.0, 0.0), 2.0), None);
    }

    #[test]
    fn a_stream_a_pixel_or_two_off_is_shown_pixel_for_pixel() {
        let bounds = Rect::new(0.0, 0.0, 1001.0, 626.0);
        // Fitted: 1001 × 626 points. The host sent 2002 × 1250 pixels, two short: shown as it
        // is, one pixel down from the edge.
        let rect = fit_picture(bounds, 1.6, (2002.0, 1250.0), 2.0).unwrap();
        assert!(near(rect, Rect::new(0.0, 0.5, 1001.0, 625.0)));
        // One pixel short: the odd pixel is left at the far edge.
        let rect = fit_picture(bounds, 1.6, (2002.0, 1251.0), 2.0).unwrap();
        assert!(near(rect, Rect::new(0.0, 0.0, 1001.0, 625.5)));
        // A stream a little larger than the room is centred the same way (and clipped by the view).
        let rect = fit_picture(bounds, 1.6, (2004.0, 1254.0), 2.0).unwrap();
        assert!(near(rect, Rect::new(-0.5, -0.5, 1002.0, 627.0)));
        // Four pixels off still counts, five does not.
        let rect = fit_picture(bounds, 1.6, (2002.0, 1248.0), 2.0).unwrap();
        assert!(near(rect, Rect::new(0.0, 1.0, 1001.0, 624.0)));
        let rect = fit_picture(bounds, 1.6, (2002.0, 1247.0), 2.0).unwrap();
        assert!(near(rect, Rect::new(0.0, 0.0, 1001.0, 626.0)));
        // A stream of another size altogether is scaled to fit.
        let rect = fit_picture(bounds, 1.6, (1280.0, 800.0), 2.0).unwrap();
        assert!(near(rect, Rect::new(0.0, 0.0, 1001.0, 626.0)));
        // On a display with one pixel per point the same pixels are twice the points: there a
        // whole point is the least it can be moved by.
        let bounds = Rect::new(0.0, 0.0, 803.0, 502.0);
        let rect = fit_picture(bounds, 1.6, (800.0, 500.0), 1.0).unwrap();
        assert!(near(rect, Rect::new(1.0, 1.0, 800.0, 500.0)));
        let rect = fit_picture(bounds, 1.6, (800.0, 500.0), 2.0).unwrap();
        assert!(near(rect, Rect::new(0.0, 0.0, 803.0, 502.0)));
    }

    #[test]
    fn points_are_normalised_from_the_top_left_of_the_picture() {
        // The picture is 400 × 250 in a view whose y points up, 25 above the view's bottom edge.
        let video = Rect::new(0.0, 25.0, 400.0, 250.0);
        assert_eq!(normalize(0.0, 275.0, video), (0.0, 0.0)); // top-left
        assert_eq!(normalize(400.0, 25.0, video), (1.0, 1.0)); // bottom-right
        assert_eq!(normalize(200.0, 150.0, video), (0.5, 0.5));
        assert_eq!(normalize(100.0, 225.0, video), (0.25, 0.2));
        // Outside the picture: held at its edge.
        assert_eq!(normalize(-50.0, 500.0, video), (0.0, 0.0));
        assert_eq!(normalize(900.0, 0.0, video), (1.0, 1.0));
        assert_eq!(normalize(200.0, 10.0, video), (0.5, 1.0));
        // No picture yet.
        assert_eq!(normalize(10.0, 10.0, Rect::new(0.0, 0.0, 0.0, 0.0)), (0.0, 0.0));
    }

    #[test]
    fn the_way_out_is_control_option_escape_and_nothing_else() {
        assert!(is_minimize_chord(53, CONTROL | OPTION));
        // Caps lock, fn and the bits that say which of two keys it was do not matter.
        assert!(is_minimize_chord(53, CONTROL | OPTION | FUNCTION | (1 << 16) | 0x121));
        assert!(!is_minimize_chord(53, CONTROL));
        assert!(!is_minimize_chord(53, OPTION));
        assert!(!is_minimize_chord(53, 0));
        assert!(!is_minimize_chord(53, CONTROL | OPTION | COMMAND));
        assert!(!is_minimize_chord(53, CONTROL | OPTION | SHIFT));
        assert!(!is_minimize_chord(12, CONTROL | OPTION)); // ⌃⌥Q
    }

    #[test]
    fn the_way_out_is_asked_for_once_and_its_escape_goes_nowhere() {
        let chord = CONTROL | OPTION;
        // Pressed: asked for. Held: nothing more, and not passed on. Released: not passed on.
        assert_eq!(escape_step(false, 53, true, false, chord, true), (KeyVerdict::Minimize, true));
        assert_eq!(escape_step(true, 53, true, true, chord, true), (KeyVerdict::Swallow, true));
        assert_eq!(escape_step(true, 53, false, false, chord, true), (KeyVerdict::Swallow, false));
        // By the time escape comes up the screen is a tile, and the modifiers may be up too.
        assert_eq!(escape_step(true, 53, true, true, 0, false), (KeyVerdict::Swallow, true));
        assert_eq!(escape_step(true, 53, false, false, 0, false), (KeyVerdict::Swallow, false));
        // Other keys go through meanwhile, and change nothing.
        assert_eq!(escape_step(true, 0, true, false, chord, true), (KeyVerdict::Pass, true));
        assert_eq!(escape_step(true, 0, false, false, 0, false), (KeyVerdict::Pass, true));
        // A plain escape is the remote Mac's, press and release.
        assert_eq!(escape_step(false, 53, true, false, 0, true), (KeyVerdict::Pass, false));
        assert_eq!(escape_step(false, 53, false, false, 0, true), (KeyVerdict::Pass, false));
        // So is the release of an escape that was pressed before Control and Option were.
        assert_eq!(escape_step(false, 53, false, false, chord, true), (KeyVerdict::Pass, false));
        // A repeat whose first press was not seen asks for nothing, but is kept all the same.
        assert_eq!(escape_step(false, 53, true, true, chord, true), (KeyVerdict::Swallow, true));
        // A screen without the keyboard does not start one.
        assert_eq!(escape_step(false, 53, true, false, chord, false), (KeyVerdict::Pass, false));
        // Pressed anew after a release that was never seen: asked for again with the keyboard,
        // an ordinary key without.
        assert_eq!(escape_step(true, 53, true, false, chord, true), (KeyVerdict::Minimize, true));
        assert_eq!(escape_step(true, 53, true, false, chord, false), (KeyVerdict::Pass, false));
    }

    #[test]
    fn held_modifiers_are_let_go_in_order() {
        assert_eq!(modifier_keys_held(0), Vec::<u16>::new());
        assert_eq!(modifier_keys_held(COMMAND), vec![55]);
        assert_eq!(modifier_keys_held(CONTROL | OPTION), vec![58, 59]);
        assert_eq!(modifier_keys_held(COMMAND | SHIFT | OPTION | CONTROL | FUNCTION), vec![55, 56, 58, 59, 63]);
        // Caps lock and the device's own bits are not keys to let go of.
        assert_eq!(modifier_keys_held((1 << 16) | 0x100), Vec::<u16>::new());
        assert_eq!(modifier_keys_held(SHIFT | (1 << 16) | 0x102), vec![56]);
    }

    fn stream(width: u16, height: u16, points_wide: u16, points_high: u16) -> StreamInfo {
        StreamInfo {
            width,
            height,
            display_points_width: points_wide,
            display_points_height: points_high,
            fps: 60,
            codec: VideoCodec::Hevc,
            chroma_444: false,
            cursor_in_video: false,
            display_refresh: 60,
            display_made_for_viewer: false,
        }
    }

    #[test]
    fn the_shape_is_the_displays_not_the_streams() {
        assert_eq!(picture_shape(&stream(2002, 1250, 1512, 945)), Some((1.6, (2002.0, 1250.0))));
        // A host that does not say how large its display is: the stream's shape has to do.
        assert_eq!(picture_shape(&stream(1920, 1080, 0, 0)), Some((16.0 / 9.0, (1920.0, 1080.0))));
        assert_eq!(picture_shape(&stream(1920, 1080, 1512, 0)), Some((16.0 / 9.0, (1920.0, 1080.0))));
        assert_eq!(picture_shape(&stream(0, 1080, 1512, 945)), None);
        assert_eq!(picture_shape(&stream(1920, 0, 1512, 945)), None);
    }

    #[test]
    fn a_viewport_is_in_whole_pixels() {
        assert_eq!(viewport_for(400.0, 300.0, 2.0, 120), Viewport { pixels_wide: 800, pixels_high: 600, display_fps: 120, scale: 2 });
        // Parts of a pixel are dropped, as `Int(_:)` drops them.
        assert_eq!(viewport_for(400.4, 300.9, 2.0, 60), Viewport { pixels_wide: 800, pixels_high: 601, display_fps: 60, scale: 2 });
        assert_eq!(viewport_for(640.0, 400.0, 1.0, 60), Viewport { pixels_wide: 640, pixels_high: 400, display_fps: 60, scale: 1 });
        assert_eq!(usable_fps(Some(120)), 120);
        assert_eq!(usable_fps(Some(0)), 60);
        assert_eq!(usable_fps(Some(-1)), 60);
        assert_eq!(usable_fps(None), 60);
    }

    #[test]
    fn a_rectangle_has_its_near_edges_and_not_its_far_ones() {
        let rect = NSRect::new(NSPoint::new(10.0, 20.0), NSSize::new(100.0, 50.0));
        assert!(contains(rect, NSPoint::new(10.0, 20.0)));
        assert!(contains(rect, NSPoint::new(109.9, 69.9)));
        assert!(!contains(rect, NSPoint::new(110.0, 40.0)));
        assert!(!contains(rect, NSPoint::new(50.0, 70.0)));
        assert!(!contains(rect, NSPoint::new(9.9, 40.0)));
        assert!(!contains(NSRect::ZERO, NSPoint::new(0.0, 0.0)));
    }
}
