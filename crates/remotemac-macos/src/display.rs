//! A display made to fit a viewer: its window's size and sharpness, its screen's refresh rate.
//! (Port of `App/Sources/Host/VirtualDisplay.swift`.)
//!
//! The Swift keeps all of this on the main actor. Here the manager's state is behind a mutex, and
//! each run of what the Swift does between two `await`s is one step on the main thread with that
//! mutex held (`main_step`); the waits in between, and the caller's `will_switch`, happen on the
//! calling thread with the state let go of.
//!
//! What sessions ask for is done one at a time (`arranging`), and whatever was done ends with
//! the same look at how the displays really are (`put_in_order`): the desktop a viewer is shown
//! is the main display, and the screens beside it are beside it. The system has a say in both
//! (it remembers arrangements, and picks a main display of its own when one goes), so it is
//! looked at again whenever a display changes, and put right.

use std::collections::{BTreeMap, HashSet};
use std::ffi::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use dispatch2::{DispatchQueue, DispatchTime, MainThreadBound};
use objc2::rc::{Allocated, Retained, autoreleasepool};
use objc2::runtime::{AnyClass, AnyObject, NSObject};
use objc2::{ClassType, MainThreadMarker, msg_send, sel};
use objc2_core_foundation::{CFArray, CFBoolean, CFDictionary, CFRetained, CFType, CGSize};
use objc2_core_graphics::{
    CGBeginDisplayConfiguration, CGCompleteDisplayConfiguration, CGConfigureDisplayMirrorOfDisplay, CGConfigureDisplayOrigin,
    CGConfigureDisplayWithDisplayMode, CGDisplayBounds, CGConfigureOption, CGDirectDisplayID, CGDisplayChangeSummaryFlags,
    CGDisplayConfigRef, CGDisplayCopyAllDisplayModes, CGDisplayCopyDisplayMode, CGDisplayIsBuiltin, CGDisplayIsMain,
    CGDisplayMirrorsDisplay, CGDisplayMode, CGDisplayModelNumber,
    CGDisplayRegisterReconfigurationCallback, CGDisplayVendorNumber, CGError, CGGetOnlineDisplayList, CGMainDisplayID,
    kCGDisplayShowDuplicateLowResolutionModes, kCGNullDirectDisplay,
};
use objc2_foundation::{NSArray, NSNumber, NSObjectNSKeyValueCoding, NSString, NSValue, ns_string};
use objc2_metal::{MTLCreateSystemDefaultDevice, MTLDevice};
use remotemac_core::{MatchedDisplayShape, RemoteDisplayChoice, VideoRequest, error, info};

use crate::util::{on_main, on_main_sync};

type Shape = MatchedDisplayShape;

/// The largest picture a display here is ever asked to hold, in pixels. Fixed when the display is made.
const MAX_PIXELS_WIDE: usize = Shape::MAX_PIXELS_WIDE;
const MAX_PIXELS_HIGH: usize = Shape::MAX_PIXELS_HIGH;
/// Identifies displays made by this app (reported back by `CGDisplayVendorNumber`).
const VENDOR_ID: u32 = 0x524D; // "RM"
const DISPLAY_NAME: &str = "RemoteMac Display";

/// On a Mac with monitors of its own, how long the display is kept after its viewer leaves, so
/// that reconnecting straight away finds every window where it was. (A Mac with no monitor keeps
/// it for as long as it is being shared: nobody is there to miss the stand-in, and the desktop is
/// not rearranged at the start and end of every session.)
const LINGER: Duration = Duration::from_secs(20);
/// After the displays change, how long the arrangement is given to settle before it is looked at.
const REVIEW_DELAY: Duration = Duration::from_millis(1500);
/// How long the system is given to do what it was asked about the arrangement, and how often it
/// is asked before that is given up.
const ORDER_SETTLES: Duration = Duration::from_millis(400);
const ORDER_TRIES: usize = 4;
/// How many looks in a row may find the arrangement wrong and fail to put it right before the
/// next is left until somebody asks for something: each try is a change, which brings a look.
const MOST_FAILED_LOOKS: u32 = 2;
/// How long a viewer is shown this Mac's own display after one made for it would not become the
/// desktop, before making one is tried again.
const GIVEN_UP_FOR: Duration = Duration::from_secs(60);
/// 'unkn': what a display with no monitor behind it reports.
const UNKNOWN_VENDOR: u32 = 0x756E_6B6E;
/// The serial number of the display made to be the desktop. A screen beside it has its number more.
const DESKTOP_SERIAL: u32 = 1;
/// The most screens beside its desktop a Mac is given.
pub const MOST_EXTRA_SCREENS: u8 = remotemac_core::Welcome::MOST_EXTRA_SCREENS;
/// What a screen beside the desktop is like until a viewer has opened it up and it can be made
/// to fit: an ordinary monitor.
const EXTRA_TO_BEGIN_WITH: Shape = Shape { points_wide: 1920, points_high: 1080, hi_dpi: false, refresh_rate: 60 };
/// The session that is nobody's: what a desktop made for a screen beside it to stand next to
/// is asked for in the name of.
const NOBODY: u64 = 0;

// MARK: The private classes

/// CoreGraphics' own virtual display (the mechanism behind Sidecar and AirPlay displays). Its
/// classes are not in the public SDK, so they are looked up by name at run time and every step can
/// come back empty — in which case the session shows the host's own display, exactly as before.
#[derive(Clone, Copy)]
struct Classes {
    descriptor: &'static AnyClass,
    settings: &'static AnyClass,
    display: &'static AnyClass,
    mode: &'static AnyClass,
}

impl Classes {
    fn find() -> Option<Self> {
        Some(Self {
            descriptor: AnyClass::get(c"CGVirtualDisplayDescriptor").filter(|class| is_ns_object(class))?,
            settings: AnyClass::get(c"CGVirtualDisplaySettings").filter(|class| is_ns_object(class))?,
            display: AnyClass::get(c"CGVirtualDisplay")?,
            mode: AnyClass::get(c"CGVirtualDisplayMode")?,
        })
    }
}

/// Whether instances of `class` are `NSObject`s (what `as? NSObject.Type` asks in the Swift).
fn is_ns_object(class: &AnyClass) -> bool {
    let mut next = Some(class);
    while let Some(class) = next {
        if ptr::eq(class, NSObject::class()) {
            return true;
        }
        next = class.superclass();
    }
    false
}

/// Whether this version of macOS still has what is needed, with the methods used here.
fn virtual_displays_available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        Classes::find().is_some_and(|classes| {
            classes.display.instance_method(sel!(initWithDescriptor:)).is_some()
                && classes.display.instance_method(sel!(applySettings:)).is_some()
                && classes.mode.instance_method(sel!(initWithWidth:height:refreshRate:)).is_some()
        })
    })
}

/// `[object setValue:value forKey:key]`, as the Swift does it: key-value coding finds the property
/// and turns a number into whatever the property holds.
fn set_value(object: &NSObject, key: &NSString, value: &AnyObject) {
    // SAFETY: `object` is an NSObject, and what is given here is of the kind each property takes:
    // a string for the name, numbers for the integers, an NSValue holding a CGSize for the size,
    // a dispatch queue, an array of modes (the tests hold the classes to that).
    unsafe { object.setValue_forKey(Some(value), key) }
}

// MARK: What can be decided without a display

/// The panel a display of this shape claims to be, in millimetres.
///
/// The system picks the mode a new display comes up in from how dense its pixels would be on a
/// panel of this size: at the 110 points per inch of an ordinary desktop it chooses Retina when
/// Retina is on offer. Claim a much larger or much smaller panel and it comes up at one pixel per
/// point, twice the size asked for, and has to be switched (a second or more).
fn panel_millimetres(shape: Shape) -> (f64, f64) {
    (shape.points_wide as f64 * 25.4 / 110.0, shape.points_high as f64 * 25.4 / 110.0)
}

/// Whether a display made here can take this shape at all.
fn can_hold(shape: Shape) -> bool {
    shape.pixels_wide() <= MAX_PIXELS_WIDE
        && shape.pixels_high() <= MAX_PIXELS_HIGH
        && shape.points_wide >= 320
        && shape.points_high >= 200
}

/// The refresh rates of the modes a display is given. The first mode is the one the display comes
/// up in. 60 Hz is offered as well so that the system has something conventional to fall back to.
fn mode_rates(refresh_rate: usize) -> Vec<usize> {
    if refresh_rate > 60 { vec![refresh_rate, 60] } else { vec![refresh_rate] }
}

/// What matters here about a display mode.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Mode {
    points_wide: usize,
    points_high: usize,
    pixels_wide: usize,
    pixels_high: usize,
    refresh_rate: f64,
}

impl Mode {
    fn of(mode: &CGDisplayMode) -> Self {
        Self {
            points_wide: CGDisplayMode::width(Some(mode)),
            points_high: CGDisplayMode::height(Some(mode)),
            pixels_wide: CGDisplayMode::pixel_width(Some(mode)),
            pixels_high: CGDisplayMode::pixel_height(Some(mode)),
            refresh_rate: CGDisplayMode::refresh_rate(Some(mode)),
        }
    }

    /// Whether this has the size and sharpness asked for. (The refresh rate is worth having but
    /// not worth giving the display up for.)
    fn has_size_of(&self, shape: Shape) -> bool {
        self.points_wide == shape.points_wide
            && self.points_high == shape.points_high
            && self.pixels_wide == shape.pixels_wide()
    }

    /// Whether this is exactly the mode asked for.
    fn is(&self, shape: Shape) -> bool {
        self.has_size_of(shape) && (self.refresh_rate - shape.refresh_rate as f64).abs() < 1.0
    }
}

/// While waiting for a display to settle: whether, at this `attempt`, it has had time to come up
/// and should be switched to the mode asked for. `nudges` is how often that has been done.
fn nudge_is_due(nudges: usize, attempt: usize) -> bool {
    nudges < 2 && attempt >= 8 + nudges * 50
}

/// What `has_own_monitor` needs to know about a display.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Attached {
    built_in: bool,
    vendor: u32,
}

/// Whether this Mac has a monitor of its own, as opposed to only the stand-in display the system
/// makes up when there is none. `others` are the displays online apart from one made here;
/// `graphics_are_headless` is asked only if nothing else settles it.
fn has_own_monitor(others: &[Attached], graphics_are_headless: impl FnOnce() -> bool) -> bool {
    if others.is_empty() {
        return false;
    }
    if others.iter().any(|display| display.built_in) {
        return true;
    }
    // The stand-in has no monitor behind it to name.
    let anonymous = others.iter().filter(|display| display.vendor == 0 || display.vendor == UNKNOWN_VENDOR).count();
    if anonymous == others.len() {
        return false;
    }
    // Or the graphics hardware itself says nothing is plugged in, and there is only the one display.
    if others.len() == 1 && graphics_are_headless() {
        return false;
    }
    true
}

/// The display to make for a viewer, or `None` to show the host's own: what the viewer chose,
/// whether one can be made here at all, and whether its window says enough to fit one to.
fn shape_wanted(request: &VideoRequest, can_make: bool, host_has_own_monitor: impl FnOnce() -> bool) -> Option<Shape> {
    let wanted = match request.display {
        RemoteDisplayChoice::HostsOwn => false,
        RemoteDisplayChoice::Matched => true,
        RemoteDisplayChoice::Automatic => !host_has_own_monitor(),
    };
    if !wanted || !can_make {
        return None;
    }
    // (With the limits of a display made here: `MAX_PIXELS_WIDE` by `MAX_PIXELS_HIGH`.)
    Shape::fitting(request)
}

/// What `prepare` has to do first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FirstStep {
    /// Show the host's own display; nothing made earlier is in the way.
    ShowOwn,
    /// Show the host's own display, once the one made earlier has gone. `shown`: this session is
    /// being shown it now, so the desktop is about to move under it.
    RemoveThenShowOwn { shown: bool },
    /// The display made earlier already has the shape wanted.
    Keep,
    /// The display made earlier is to be given this shape.
    Reshape(Shape),
    /// There is no display yet: make one of this shape.
    Make(Shape),
}

/// `wanted`: the display to make for the viewer, if any (`shape_wanted`). `existing`: the shape of
/// the one made earlier, if there is one. `shown`: whether this session is already being shown it.
fn first_step(wanted: Option<Shape>, existing: Option<Shape>, shown: bool) -> FirstStep {
    match (wanted, existing) {
        (None, None) => FirstStep::ShowOwn,
        // One made earlier — for this viewer, or left from the one before — has to go first.
        (None, Some(_)) => FirstStep::RemoveThenShowOwn { shown },
        (Some(shape), Some(existing)) if existing == shape => FirstStep::Keep,
        (Some(shape), Some(_)) => FirstStep::Reshape(shape),
        (Some(shape), None) => FirstStep::Make(shape),
    }
}

/// Whether the display `made` for the viewer is what the desktop is on: it is the main display,
/// or the main display mirrors it (`main_mirrors`: what `CGDisplayMirrorsDisplay(main)` says).
fn shows_desktop(made: u32, main: u32, main_mirrors: u32) -> bool {
    main == made || main_mirrors == made
}

/// After the display `old` was removed: whether this Mac's own is the desktop again.
fn own_desktop_is_back(old: u32, old_is_online: bool, main: u32, online: usize) -> bool {
    !old_is_online && main != old && online != 0
}

// MARK: What the host has

/// Displays made here that have been let go of. The system goes on listing one for a moment, as
/// if it were a monitor of this Mac's own.
static GOING: Mutex<Vec<CGDirectDisplayID>> = Mutex::new(Vec::new());

/// `listed` without those that are on their way out (`going`, which forgets the ones that have gone).
fn without_going(listed: &[u32], going: &mut Vec<u32>) -> Vec<u32> {
    going.retain(|id| listed.contains(id));
    listed.iter().copied().filter(|id| !going.contains(id)).collect()
}

/// The displays there are, but for those made here that are on their way out.
fn online_displays() -> Vec<CGDirectDisplayID> {
    without_going(&listed_displays(), &mut GOING.lock().unwrap_or_else(PoisonError::into_inner))
}

/// Whether the system lists a display. (`CGDisplayIsOnline` can't be asked: it goes on saying yes
/// of one made here that has gone.)
fn is_listed(id: CGDirectDisplayID) -> bool {
    listed_displays().contains(&id)
}

fn listed_displays() -> Vec<CGDirectDisplayID> {
    let mut ids = [0 as CGDirectDisplayID; 32];
    let mut count: u32 = 0;
    // SAFETY: `ids` has room for as many as it is said to have, and `count` is a place for the
    // number filled in.
    if unsafe { CGGetOnlineDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut count) } != CGError::Success {
        return Vec::new();
    }
    ids[..(count as usize).min(ids.len())].to_vec()
}

fn current_mode(id: CGDirectDisplayID) -> Option<Mode> {
    CGDisplayCopyDisplayMode(id).map(|mode| Mode::of(&mode))
}

/// Every mode a display offers, the plain (one pixel per point) variants of its Retina modes
/// among them. `None` if the system has no such list for it.
fn modes_on_offer(id: CGDirectDisplayID) -> Option<Vec<CFRetained<CGDisplayMode>>> {
    // SAFETY: a constant of CoreGraphics', there for as long as the framework is.
    let key = unsafe { kCGDisplayShowDuplicateLowResolutionModes };
    let options = CFDictionary::from_slices(&[key], &[CFBoolean::new(true)]);
    // SAFETY: the option is a boolean under a string key, as the function expects.
    let modes = unsafe { CGDisplayCopyAllDisplayModes(id, Some(options.as_opaque())) }?;
    // SAFETY: what CoreGraphics puts in an array are CoreFoundation objects; whether each is a
    // display mode is checked below.
    let modes: &CFArray<CFType> = unsafe { modes.cast_unchecked() };
    modes.iter().map(|mode| mode.downcast::<CGDisplayMode>().ok()).collect()
}

fn describe(id: CGDirectDisplayID) -> String {
    let mode = current_mode(id);
    format!(
        "{id}[{}{}vendor 0x{:x} model 0x{:x} {}x{} pt {}x{} px {:.0} Hz]",
        if CGDisplayIsBuiltin(id) { "built-in " } else { "" },
        if CGDisplayIsMain(id) { "main " } else { "" },
        CGDisplayVendorNumber(id),
        CGDisplayModelNumber(id),
        mode.map_or(0, |mode| mode.points_wide),
        mode.map_or(0, |mode| mode.points_high),
        mode.map_or(0, |mode| mode.pixels_wide),
        mode.map_or(0, |mode| mode.pixels_high),
        mode.map_or(0.0, |mode| mode.refresh_rate),
    )
}

fn describe_all(ids: &[CGDirectDisplayID]) -> String {
    if ids.is_empty() {
        "no display".to_string()
    } else {
        ids.iter().map(|&id| describe(id)).collect::<Vec<_>>().join(", ")
    }
}

/// `has_own_monitor`, of the displays `others` as the system describes them.
fn host_has_own_monitor(others: &[CGDirectDisplayID]) -> bool {
    let attached: Vec<Attached> = others
        .iter()
        .map(|&id| Attached { built_in: CGDisplayIsBuiltin(id), vendor: CGDisplayVendorNumber(id) })
        .collect();
    has_own_monitor(&attached, graphics_are_headless)
}

/// Whether the graphics hardware itself says that nothing is plugged in.
fn graphics_are_headless() -> bool {
    MTLCreateSystemDefaultDevice().is_some_and(|device| device.isHeadless())
}

// MARK: The display

/// A display that exists only in software, made to measure for a viewer.
///
/// A Mac with no monitor attached still has one display as far as apps can tell: a stand-in the
/// window server makes up so there is somewhere to draw — 1920×1080, not Retina, 60 Hz. Streaming
/// that can never look or move better than it does. A display made here is as large and as sharp
/// as the viewer's window and refreshes as fast as the viewer's screen, so the desktop is rendered
/// for the viewer in the first place: pixel for pixel, at up to 120 frames a second.
///
/// Main thread only: the window server tells an app about its displays through the main run loop.
/// (Whatever makes, changes or lets go of one takes a `MainThreadMarker` to say so.)
struct VirtualDisplay {
    classes: Classes,
    /// The `CGVirtualDisplay`. The display exists for exactly as long as this object does.
    object: MainThreadBound<Retained<NSObject>>,
    display_id: CGDirectDisplayID,
    shape: Shape,
    _leaves: Leaves,
}

/// Goes with a display made here, and has it known to be on its way out from then on.
struct Leaves(CGDirectDisplayID);

impl Drop for Leaves {
    fn drop(&mut self) {
        GOING.lock().unwrap_or_else(PoisonError::into_inner).push(self.0);
    }
}

impl VirtualDisplay {
    /// `serial`: which of the displays made here it is, for the system to know it by: where it
    /// was put in the arrangement, and what was on it. 1 is the desktop's.
    fn new(shape: Shape, serial: u32, main: MainThreadMarker) -> Option<Self> {
        if !virtual_displays_available() {
            return None;
        }
        Self::of(Classes::find()?, shape, serial, main)
    }

    /// A display made with these classes. (The system's, but for the tests' stand-ins.)
    fn of(classes: Classes, shape: Shape, serial: u32, main: MainThreadMarker) -> Option<Self> {
        if !is_ns_object(classes.display) {
            return None;
        }
        // Nothing made here may outlive this call in an autorelease pool: the display exists for
        // exactly as long as its object does.
        let made: Option<Retained<NSObject>> = autoreleasepool(|_| {
            // SAFETY: the class is a subclass of NSObject (`Classes::find`), so `alloc` and
            // `init` give an NSObject or nothing.
            let descriptor: Option<Retained<NSObject>> = unsafe {
                let allocated: Allocated<NSObject> = msg_send![classes.descriptor, alloc];
                msg_send![allocated, init]
            };
            let descriptor = descriptor?;
            set_value(&descriptor, ns_string!("name"), &NSString::from_str(DISPLAY_NAME));
            set_value(&descriptor, ns_string!("maxPixelsWide"), &NSNumber::new_isize(MAX_PIXELS_WIDE as isize));
            set_value(&descriptor, ns_string!("maxPixelsHigh"), &NSNumber::new_isize(MAX_PIXELS_HIGH as isize));
            // See `panel_millimetres` for why the size is what it is.
            let (width, height) = panel_millimetres(shape);
            // SAFETY: an NSValue can hold any CGSize.
            let size = unsafe { NSValue::valueWithSize(CGSize { width, height }) };
            set_value(&descriptor, ns_string!("sizeInMillimeters"), &size);
            set_value(&descriptor, ns_string!("vendorID"), &NSNumber::new_u32(VENDOR_ID));
            set_value(&descriptor, ns_string!("productID"), &NSNumber::new_isize(1));
            set_value(&descriptor, ns_string!("serialNum"), &NSNumber::new_isize(serial as isize));
            let queue: &AnyObject = DispatchQueue::main().as_ref();
            set_value(&descriptor, ns_string!("queue"), queue);
            // SAFETY: the class is a subclass of NSObject (checked above) with an
            // `initWithDescriptor:` (`virtual_displays_available`) that takes the descriptor made
            // here and gives the display, retained, or nothing.
            unsafe {
                let allocated: Allocated<NSObject> = msg_send![classes.display, alloc];
                msg_send![allocated, initWithDescriptor: &*descriptor]
            }
        });
        let made = made?;
        let display_id = made
            .valueForKey(ns_string!("displayID"))
            .and_then(|value| value.downcast::<NSNumber>().ok())
            .map_or(0, |number| number.as_u32());
        // (Giving up here lets go of the object, and the display goes with it.)
        if display_id == 0 || !apply_settings(&classes, shape, &made, main) {
            return None;
        }
        Some(Self { classes, object: MainThreadBound::new(made, main), display_id, shape, _leaves: Leaves(display_id) })
    }

    /// Give the display a new size, sharpness or refresh rate. It stays the same display (same
    /// ID, same place in the arrangement); windows on it are moved to fit by the system, as when
    /// a monitor's resolution is changed in System Settings.
    fn apply(&mut self, new_shape: Shape, main: MainThreadMarker) -> bool {
        if !apply_settings(&self.classes, new_shape, self.object.get(main), main) {
            return false;
        }
        self.shape = new_shape;
        true
    }

    /// The mode the display is in, if it is there.
    fn mode(&self) -> Option<Mode> {
        if !is_listed(self.display_id) {
            return None;
        }
        current_mode(self.display_id)
    }

    /// Whether the display is there with the size and sharpness asked for. (The refresh rate is
    /// worth having but not worth giving the display up for.)
    fn has_wanted_size(&self) -> bool {
        self.mode().is_some_and(|mode| mode.has_size_of(self.shape))
    }

    /// Whether the display has come up in exactly the mode asked for.
    fn is_settled(&self) -> bool {
        self.mode().is_some_and(|mode| mode.is(self.shape))
    }

    /// Switch to the mode asked for, if the system chose another of the ones on offer (the plain,
    /// non-Retina variant of the same size, or 60 Hz). False if that mode isn't on offer (yet).
    fn select_wanted_mode(&self, _main: MainThreadMarker) -> bool {
        if !is_listed(self.display_id) {
            return false;
        }
        let Some(on_offer) = modes_on_offer(self.display_id) else { return false };
        let Some(wanted) = on_offer.iter().find(|mode| Mode::of(mode).is(self.shape)) else { return false };
        let mut config: CGDisplayConfigRef = ptr::null_mut();
        // SAFETY: `config` is a place for the configuration begun here; it is used only if one
        // was begun, with a display mode that is alive, and completed (which ends it) once.
        unsafe {
            if CGBeginDisplayConfiguration(&mut config) != CGError::Success {
                return false;
            }
            CGConfigureDisplayWithDisplayMode(config, self.display_id, Some(wanted), None);
            CGCompleteDisplayConfiguration(config, CGConfigureOption::ForAppOnly) == CGError::Success
        }
    }
}

/// Give `display` (a `CGVirtualDisplay`) the modes and sharpness of `shape`.
fn apply_settings(classes: &Classes, shape: Shape, display: &NSObject, _main: MainThreadMarker) -> bool {
    if !can_hold(shape) {
        return false;
    }
    autoreleasepool(|_| {
        let mut modes: Vec<Retained<AnyObject>> = Vec::new();
        for rate in mode_rates(shape.refresh_rate) {
            // SAFETY: `initWithWidth:height:refreshRate:` is there (`virtual_displays_available`)
            // and takes two unsigned 32-bit numbers and a double, as given, and returns the mode,
            // retained, or nothing.
            let mode: Option<Retained<AnyObject>> = unsafe {
                let allocated: Allocated<AnyObject> = msg_send![classes.mode, alloc];
                msg_send![
                    allocated,
                    initWithWidth: shape.points_wide as u32,
                    height: shape.points_high as u32,
                    refreshRate: rate as f64,
                ]
            };
            let Some(mode) = mode else { return false };
            modes.push(mode);
        }
        // SAFETY: the class is a subclass of NSObject (`Classes::find`), so `alloc` and `init`
        // give an NSObject or nothing.
        let settings: Option<Retained<NSObject>> = unsafe {
            let allocated: Allocated<NSObject> = msg_send![classes.settings, alloc];
            msg_send![allocated, init]
        };
        let Some(settings) = settings else { return false };
        set_value(&settings, ns_string!("hiDPI"), &NSNumber::new_isize(if shape.hi_dpi { 1 } else { 0 }));
        set_value(&settings, ns_string!("modes"), &NSArray::from_retained_slice(&modes));
        // SAFETY: `display` is a CGVirtualDisplay, whose `applySettings:`
        // (`virtual_displays_available`) takes the settings made here and returns a BOOL.
        unsafe { msg_send![display, applySettings: &*settings] }
    })
}

// MARK: The manager

/// Decides which display a viewer is shown, and owns the one made for it.
pub struct HostDisplayManager {
    state: Mutex<State>,
    /// Testing: leave the other displays alone (the display made for the viewer becomes an extra,
    /// empty desktop beside them) instead of making them mirror it. A Mac whose screens are in
    /// use by the person running the test should not have them taken over.
    leaves_other_displays_alone: AtomicBool,
    /// Held by whoever is making, changing or removing displays, from the first step to the
    /// last: two viewers that arrive together would each find no desktop and make one. Never
    /// waited for on the main thread, which the one holding it is waiting for.
    arranging: Mutex<()>,
    /// Told once the displays have changed and been put in order (see `on_change`).
    listener: Mutex<Option<Listener>>,
}

type Listener = Arc<dyn Fn() + Send + Sync>;

/// A screen beside this Mac's desktop: a display of its own, made for whoever looks at it.
struct Extra {
    display: VirtualDisplay,
    /// Sessions being shown it. (One at a time, but the one leaving and the one arriving overlap.)
    users: HashSet<u64>,
    /// The number of the linger that is to remove it, while one is waiting.
    removal: Option<u64>,
}

struct State {
    display: Option<VirtualDisplay>,
    /// The screens beside the desktop, by their numbers (1 and up).
    extras: BTreeMap<u8, Extra>,
    /// Sessions being shown the display. (One at a time, but the one leaving and the one arriving overlap.)
    users: HashSet<u64>,
    mirrored: Vec<CGDirectDisplayID>,
    /// The number of the linger that is to remove the display, while one is waiting. Called off
    /// by taking the number away: one whose number is no longer here does nothing.
    removal: Option<u64>,
    /// The number of the look at the displays that follows a change to them, likewise.
    review: Option<u64>,
    /// The number last given to a linger or a review.
    timers: u64,
    watching: bool,
    sharing: bool,
    /// Looks in a row that could not put the displays in order (see `MOST_FAILED_LOOKS`).
    failed_looks: u32,
    /// Until when no display is made for a viewer, one having failed to become the desktop.
    given_up_until: Option<Instant>,
    /// What is wrong with the displays, for the viewer to be told.
    trouble: Option<String>,
}

impl State {
    /// The display made here, if it is still the one with this ID: the desktop's, or a
    /// screen's beside it.
    fn made(&self, id: CGDirectDisplayID) -> Option<&VirtualDisplay> {
        self.display
            .as_ref()
            .filter(|display| display.display_id == id)
            .or_else(|| self.extras.values().map(|extra| &extra.display).find(|display| display.display_id == id))
    }

    fn next_timer(&mut self) -> u64 {
        self.timers += 1;
        self.timers
    }
}

/// The display currently made for a viewer, readable from any thread (0 = none).
static CURRENT_ID: AtomicU32 = AtomicU32::new(0);

const _: () = {
    const fn sendable<T: Send + Sync>() {}
    sendable::<HostDisplayManager>();
};

impl HostDisplayManager {
    pub fn shared() -> &'static HostDisplayManager {
        static SHARED: OnceLock<HostDisplayManager> = OnceLock::new();
        SHARED.get_or_init(|| HostDisplayManager {
            state: Mutex::new(State {
                display: None,
                extras: BTreeMap::new(),
                users: HashSet::new(),
                mirrored: Vec::new(),
                removal: None,
                review: None,
                timers: 0,
                watching: false,
                sharing: true,
                failed_looks: 0,
                given_up_until: None,
                trouble: None,
            }),
            arranging: Mutex::new(()),
            listener: Mutex::new(None),
            leaves_other_displays_alone: AtomicBool::new(std::env::var_os("REMOTEMAC_DISPLAY_EXTEND").is_some()),
        })
    }

    /// Whether this system can make displays at all.
    pub fn is_available() -> bool {
        virtual_displays_available()
    }

    /// The display made for a viewer, if there is one now (0 if not).
    pub fn current_id() -> u32 {
        CURRENT_ID.load(Ordering::SeqCst)
    }

    /// Whether the host's other displays are left alone when a display is made for a viewer,
    /// instead of being made to mirror it (testing; on from the start if `REMOTEMAC_DISPLAY_EXTEND`
    /// is in the environment).
    pub fn leaves_other_displays_alone(&self) -> bool {
        self.leaves_other_displays_alone.load(Ordering::SeqCst)
    }

    pub fn set_leaves_other_displays_alone(&self, on: bool) {
        self.leaves_other_displays_alone.store(on, Ordering::SeqCst);
    }

    /// Decide which display `session`'s viewer is shown, making or reshaping one to fit
    /// `request` if that is what it asks for (see `RemoteDisplayChoice`). Returns the display to
    /// capture; `None`: this Mac's main display. Called when a session starts and whenever its
    /// viewer asks for something different.
    ///
    /// `will_switch` is called first, on the calling thread, if the desktop is about to move from
    /// one display to another — one being made, or one no longer wanted being removed. With no
    /// monitor attached the two are never there together (the system's stand-in goes when a
    /// display appears and only returns once it has gone), so a capture cannot be pointed from one
    /// to the other: it has to stop, and start again after.
    ///
    /// Takes a moment (the system has to settle on the new arrangement): not for the main thread,
    /// which has to be running its run loop meanwhile.
    pub fn prepare(&self, request: &VideoRequest, session: u64, will_switch: &mut dyn FnMut()) -> Option<u32> {
        // The one that has this may be waiting for a session that is leaving: `release` says
        // that it has left before it waits for its turn.
        let _turn = self.turn();
        self.prepare_desktop(request, session, will_switch)
    }

    /// `prepare`, for whoever has the turn: the display is chosen, and then seen to be the
    /// desktop. One that will not be is made again from nothing, once; and if that is no better,
    /// this Mac's own is shown, which is where its windows are.
    fn prepare_desktop(&self, request: &VideoRequest, session: u64, will_switch: &mut dyn FnMut()) -> Option<u32> {
        let mut shown = self.choose(request, session, will_switch);
        main_step(|state, _| state.failed_looks = 0);
        for again in [true, false] {
            let Err(why) = self.put_in_order() else {
                main_step(|state, _| {
                    // (Still true, while making one is given up.)
                    if state.given_up_until.is_none_or(|until| Instant::now() >= until) {
                        state.given_up_until = None;
                        state.trouble = None;
                    }
                });
                return shown;
            };
            if shown.is_none() {
                // Nothing here was made for this viewer: what it sees is this Mac's own to arrange.
                break;
            }
            will_switch();
            error!("display: {why}; {}", if again { "making the desktop again" } else { "showing this Mac's own" });
            wait_for_own_desktop(main_step(move |state, main| {
                remove_idle_extras(state);
                state.users.clear();
                if !again {
                    state.given_up_until = Some(Instant::now() + GIVEN_UP_FOR);
                    state.trouble = Some(format!("The desktop made for this window couldn't be put in place ({why}). This is that Mac's own display."));
                }
                remove(state, main)
            }));
            shown = if again { self.choose(request, session, will_switch) } else { None };
        }
        shown
    }

    /// The first half of `prepare_desktop`: which display, made or changed if need be.
    fn choose(&self, request: &VideoRequest, session: u64, will_switch: &mut dyn FnMut()) -> Option<u32> {
        let began = Instant::now();
        let request = *request;
        match main_step(move |state, main| begin(state, &request, session, main)) {
            Begun::Decided(display) => display,
            Begun::RemovingToShowOwn { shown } => {
                if shown {
                    will_switch();
                }
                self.state().users.remove(&session);
                for _ in 0..60 {
                    // An earlier session is still leaving.
                    let leaving = !self.state().users.is_empty();
                    if leaving {
                        thread::sleep(Duration::from_millis(50));
                    }
                }
                wait_for_own_desktop(main_step(
                    |state, main| if state.users.is_empty() { remove(state, main) } else { None },
                ));
                None
            }
            Begun::Reshaping { id, shape } => {
                settle(id);
                main_step(move |state, _| {
                    if state.made(id).is_some_and(|display| display.has_wanted_size()) {
                        info!("display: now {} ({:.0} ms)", describe(id), milliseconds_since(began));
                    } else {
                        // Still the viewer's display, and still shown: the stream is scaled to the window as for any other.
                        error!("display: asked for {shape:?}, got {}", describe(id));
                    }
                    state.users.insert(session);
                });
                Some(id)
            }
            Begun::Making(shape) => {
                will_switch();
                make(shape, session, began)
            }
        }
    }

    /// `session` is over. The display made for its viewer may stay for the viewer's return.
    pub fn release(&self, session: u64) {
        {
            let mut state = self.state();
            state.users.remove(&session);
            if state.display.is_none() || !state.users.is_empty() {
                return;
            }
        }
        let _turn = self.turn();
        self.release_desktop();
    }

    fn release_desktop(&self) {
        let removed = main_step(move |state, main| {
            // (On the way to the main thread the display may have gone, or found another viewer.)
            if state.display.is_none() || !state.users.is_empty() {
                return None;
            }
            if !state.sharing {
                return remove(state, main);
            }
            // With no monitor attached, keep it: see `LINGER`.
            if !host_has_own_monitor(&other_displays(state)) || state.removal.is_some() {
                return None;
            }
            let number = state.next_timer();
            state.removal = Some(number);
            later_on_main(LINGER, move |state, main| {
                if state.removal != Some(number) || !state.users.is_empty() {
                    return;
                }
                state.removal = None;
                remove_now(state, main);
            });
            None
        });
        wait_for_own_desktop(removed);
    }

    /// The host has been switched on or off: off, nothing made here outlives it.
    pub fn set_sharing(&self, on: bool) {
        {
            let mut state = self.state();
            state.sharing = on;
            let nothing_idle = (state.display.is_none() || !state.users.is_empty()) && state.extras.values().all(|extra| !extra.users.is_empty());
            if on || nothing_idle {
                return;
            }
        }
        main_step(|state, main| {
            remove_idle_extras(state);
            if state.users.is_empty() {
                remove_now(state, main);
            }
        });
    }

    // MARK: Screens beside the desktop

    /// How many screens beside its desktop this Mac can be given.
    pub fn extra_screens() -> u8 {
        if virtual_displays_available() { MOST_EXTRA_SCREENS } else { 0 }
    }

    /// The display that is this Mac's screen `number` beside its desktop (1 and up), for
    /// `session` to be shown: made if it is not there yet, and given the shape that fits
    /// `fit`, the request of a viewer that has it opened up. With no such request (a viewer
    /// that is only watching says nothing of the room it would have) it stays the shape it
    /// is, or starts out an ordinary monitor's. `None`: it could not be made.
    ///
    /// It is a display like one plugged in: to the right of the desktop and of the screens
    /// with lower numbers, with a desktop picture and nothing else on it until a window is
    /// moved there. The desktop itself is left as it is, whichever display it is on. Only a
    /// Mac with no monitor is given one first if it has none made yet: the system's stand-in
    /// goes when a display appears, and every window would land on the screen that was
    /// meant to be beside them.
    ///
    /// Takes a moment, as `prepare` does: not for the main thread.
    pub fn prepare_extra(&self, number: u8, fit: Option<&VideoRequest>, session: u64) -> Option<u32> {
        if number == 0 || number > MOST_EXTRA_SCREENS {
            return None;
        }
        let _turn = self.turn();
        let id = self.choose_extra(number, fit, session)?;
        main_step(|state, _| state.failed_looks = 0);
        if let Err(why) = self.put_in_order() {
            // It is there and can be shown: only where it is isn't what it should be.
            error!("display: {why}, with screen {number} there");
        }
        Some(id)
    }

    /// The display that is screen `number`, made or changed if need be, for whoever has the turn.
    fn choose_extra(&self, number: u8, fit: Option<&VideoRequest>, session: u64) -> Option<u32> {
        let began = Instant::now();
        let fit = fit.and_then(Shape::fitting);
        enum Step {
            Keep(CGDirectDisplayID),
            Reshaping(CGDirectDisplayID, Shape),
            /// With a desktop to make first, for a Mac that has no monitor and none made.
            Make { desktop_first: bool },
        }
        let step = main_step(move |state, main| {
            forget_gone(state, main);
            let Some(extra) = state.extras.get_mut(&number) else {
                let headless = !host_has_own_monitor(&other_displays(state));
                return Step::Make { desktop_first: headless && state.display.is_none() };
            };
            extra.removal = None;
            extra.users.insert(session);
            let id = extra.display.display_id;
            match fit {
                Some(shape) if shape != extra.display.shape => {
                    if extra.display.apply(shape, main) {
                        Step::Reshaping(id, shape)
                    } else {
                        error!("display: could not change screen {number} to {shape:?}; it stays as it is");
                        Step::Keep(id)
                    }
                }
                _ => Step::Keep(id),
            }
        });
        match step {
            Step::Keep(id) => Some(id),
            Step::Reshaping(id, shape) => {
                settle(id);
                main_step(move |state, _| {
                    if state.made(id).is_some_and(|display| display.has_wanted_size()) {
                        info!("display: screen {number} is now {} ({:.0} ms)", describe(id), milliseconds_since(began));
                    } else {
                        // Still its screen, and still shown: the stream is scaled to the window as for any other.
                        error!("display: asked for {shape:?} for screen {number}, got {}", describe(id));
                    }
                });
                Some(id)
            }
            Step::Make { desktop_first } => {
                if desktop_first {
                    // As for a viewer of the desktop that asks for one made to fit, and then
                    // leaves: a Mac with no monitor keeps it for as long as it is shared.
                    let mut request = VideoRequest::new(3840, 2160);
                    request.viewport_scale = 2;
                    request.display = RemoteDisplayChoice::Matched;
                    self.prepare_desktop(&request, NOBODY, &mut || {});
                    self.state().users.remove(&NOBODY);
                }
                let shape = fit.unwrap_or(EXTRA_TO_BEGIN_WITH);
                let id = main_step(move |state, main| {
                    // (Made meanwhile for another session: that one is it.)
                    if let Some(extra) = state.extras.get_mut(&number) {
                        extra.users.insert(session);
                        return Some(extra.display.display_id);
                    }
                    let Some(fresh) = VirtualDisplay::new(shape, DESKTOP_SERIAL + u32::from(number), main) else {
                        error!("display: could not make screen {number}");
                        return None;
                    };
                    let id = fresh.display_id;
                    state.extras.insert(number, Extra { display: fresh, users: HashSet::from([session]), removal: None });
                    watch_for_monitors(state, main);
                    Some(id)
                })?;
                settle(id);
                main_step(move |_, _| {
                    info!("display: made screen {number}, {} ({:.0} ms)", describe(id), milliseconds_since(began));
                });
                Some(id)
            }
        }
    }

    /// `session` is no longer shown screen `number`. The screen stays for the next one, with
    /// what is on it, for as long as this Mac is shared and has no monitor of its own; on one
    /// that has, where it is a screen nobody can see, it goes after a while (`LINGER`).
    pub fn release_extra(&self, number: u8, session: u64) {
        {
            let mut state = self.state();
            let Some(extra) = state.extras.get_mut(&number) else { return };
            extra.users.remove(&session);
            if !extra.users.is_empty() {
                return;
            }
        }
        let _turn = self.turn();
        main_step(move |state, _| {
            let sharing = state.sharing;
            let has_monitor = host_has_own_monitor(&other_displays(state));
            let timer = state.next_timer();
            let Some(extra) = state.extras.get_mut(&number) else { return };
            if !extra.users.is_empty() {
                return;
            }
            if !sharing {
                state.extras.remove(&number);
                info!("display: removed screen {number}");
            } else if has_monitor && extra.removal.is_none() {
                extra.removal = Some(timer);
                later_on_main(LINGER, move |state, _| {
                    if state.extras.get(&number).is_some_and(|extra| extra.removal == Some(timer) && extra.users.is_empty()) {
                        state.extras.remove(&number);
                        info!("display: removed screen {number}");
                    }
                });
            }
        });
    }

    /// Screen `number` beside the desktop is not wanted any more: it goes, and what was on it is
    /// the desktop's. Says whether there was one. Not for the main thread.
    pub fn remove_extra(&self, number: u8) -> bool {
        if !self.state().extras.contains_key(&number) {
            return false;
        }
        let _turn = self.turn();
        let gone = main_step(move |state, _| state.extras.remove(&number).map(|extra| extra.display.display_id));
        if let Some(id) = gone {
            info!("display: removed screen {number}, as it was asked to be");
            wait_until_gone(id);
            if let Err(why) = self.put_in_order() {
                error!("display: {why}, with screen {number} gone");
            }
        }
        gone.is_some()
    }

    // MARK: Putting it right

    /// Take away everything made here, whoever is being shown it, and forget what went wrong: this
    /// Mac has only what it has of its own, and the next viewer is given displays made from
    /// nothing. For sessions that have been ended. Not for the main thread.
    pub fn reset(&self) {
        let _turn = self.turn();
        let removed = main_step(|state, main| {
            let extra = state.extras.values().next().map(|extra| extra.display.display_id);
            info!("display: starting over, as asked; there are {}", describe_all(&online_displays()));
            state.extras.clear();
            state.users.clear();
            state.failed_looks = 0;
            state.given_up_until = None;
            state.trouble = None;
            remove(state, main).or(extra)
        });
        wait_for_own_desktop(removed);
        if let Err(why) = self.put_in_order() {
            error!("display: {why}, after starting over");
        }
        info!("display: started over; there are {}", describe_all(&online_displays()));
    }

    /// What is wrong with the displays, in words for a viewer, if anything is.
    pub fn trouble(&self) -> Option<String> {
        self.state().trouble.clone()
    }

    /// Have `listener` called whenever the displays have changed, by whatever means, and been
    /// put in order: what was being shown may be somewhere else, or another size. On a thread
    /// that may wait. One at a time: the last given.
    pub fn on_change(&self, listener: impl Fn() + Send + Sync + 'static) {
        *self.listener.lock().unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(listener));
    }

    /// Wait until nobody else is making or changing displays.
    fn turn(&self) -> MutexGuard<'_, ()> {
        self.arranging.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// See that the displays are arranged as they are to be (`arrangement`), and arrange them if
    /// not, until they are or it has been tried often enough. For whoever has the turn.
    fn put_in_order(&self) -> Result<(), String> {
        for attempt in 0..ORDER_TRIES {
            let last = attempt + 1 == ORDER_TRIES;
            let wrong = main_step(move |state, _| {
                let displays = placed(&online_displays());
                let wanted = wanted_arrangement(state, &displays);
                if wanted.is_empty() {
                    state.failed_looks = 0;
                    if attempt > 0 {
                        info!("display: in order: {}", describe_all(&online_displays()));
                    }
                    return None;
                }
                if last {
                    state.failed_looks += 1;
                    error!("display: still not in order: {wanted:?}; there are {displays:?}");
                } else {
                    info!("display: putting in order: {wanted:?}; there are {displays:?}");
                    if !wanted.apply() {
                        error!("display: the system refused that arrangement");
                    }
                    for id in &wanted.follow {
                        if !state.mirrored.contains(id) {
                            state.mirrored.push(*id);
                        }
                    }
                }
                Some(wanted.what_is_wrong())
            });
            match wrong {
                None => return Ok(()),
                Some(why) if last => return Err(why.to_string()),
                Some(_) => thread::sleep(ORDER_SETTLES),
            }
        }
        Ok(())
    }

    /// The displays have changed, and settled since: what is kept for nobody on a Mac that has a
    /// monitor now goes, the rest is put in order, and the sessions are told.
    fn look_again(&self) {
        let _turn = self.turn();
        let tired = main_step(|state, main| {
            remove_what_a_monitor_replaces(state, main);
            state.failed_looks >= MOST_FAILED_LOOKS
        });
        if !tired && let Err(why) = self.put_in_order() {
            error!("display: {why}");
        }
        let listener = self.listener.lock().unwrap_or_else(PoisonError::into_inner).clone();
        if let Some(listener) = listener {
            listener();
        }
    }

    /// The display that is screen `number` beside the desktop now, if it is made (0 if not).
    pub fn extra_id(&self, number: u8) -> u32 {
        self.state().extras.get(&number).map_or(0, |extra| extra.display.display_id)
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Do `work` on the main thread with the manager's state, and wait for what it returns: one
/// uninterrupted run of what the Swift does on the main actor between two `await`s. (Never called
/// with the state locked: the main thread would wait for it for ever.)
fn main_step<R: Send + 'static>(work: impl FnOnce(&mut State, MainThreadMarker) -> R + Send + 'static) -> R {
    let outcome = on_main_sync(move || {
        // A panic is brought back to the thread that asked, rather than unwinding into libdispatch.
        catch_unwind(AssertUnwindSafe(move || {
            let main = MainThreadMarker::new().expect("on_main_sync to do its work on the main thread");
            work(&mut HostDisplayManager::shared().state(), main)
        }))
    });
    match outcome {
        Ok(result) => result,
        Err(panic) => resume_unwind(panic),
    }
}

/// Do `work` on the main thread with the manager's state once `delay` has passed (at its next
/// turn, if none), without waiting for it.
fn later_on_main(delay: Duration, work: impl FnOnce(&mut State, MainThreadMarker) + Send + 'static) {
    let work = move || {
        // A panic must not unwind into libdispatch.
        let outcome = catch_unwind(AssertUnwindSafe(move || {
            if let Some(main) = MainThreadMarker::new() {
                work(&mut HostDisplayManager::shared().state(), main);
            }
        }));
        if outcome.is_err() {
            error!("display: something went wrong looking after the display made for the viewer");
        }
    };
    if delay.is_zero() {
        on_main(work);
    } else {
        let _ = DispatchQueue::main().after(DispatchTime::NOW.time(delay.as_nanos() as i64), work);
    }
}

fn milliseconds_since(began: Instant) -> f64 {
    began.elapsed().as_secs_f64() * 1000.0
}

fn set_current(state: &mut State, display: Option<VirtualDisplay>, _main: MainThreadMarker) {
    let id = display.as_ref().map_or(0, |display| display.display_id);
    state.display = display;
    CURRENT_ID.store(id, Ordering::SeqCst);
}

/// The displays that are this Mac's own: all but the ones made here, the desktop's and the
/// screens' beside it.
fn other_displays(state: &State) -> Vec<CGDirectDisplayID> {
    let made = state.display.as_ref().map(|display| display.display_id);
    let extras: Vec<CGDirectDisplayID> = state.extras.values().map(|extra| extra.display.display_id).collect();
    online_displays().into_iter().filter(|&id| Some(id) != made && !extras.contains(&id)).collect()
}

/// Take away the screens beside the desktop that nobody is being shown. (Each goes with its
/// object: the system moves what was on it to a display that is left.)
fn remove_idle_extras(state: &mut State) {
    let before = state.extras.len();
    state.extras.retain(|_, extra| !extra.users.is_empty());
    if state.extras.len() != before {
        info!("display: removed {} screen(s) beside the desktop", before - state.extras.len());
    }
}

/// Where each screen beside the desktop goes, left edge and top: in a row to the right of
/// everything else, in the order of their numbers, tops level with the desktop's. `others`:
/// the left edge, top and width of each display that is not one of them (the desktop first).
/// `extras`: the width of each, in the order of their numbers.
fn extra_origins(others: &[(i32, i32, i32)], extras: &[i32]) -> Vec<(i32, i32)> {
    let top = others.first().map_or(0, |&(_, top, _)| top);
    let mut left = others.iter().map(|&(left, _, wide)| left + wide).max().unwrap_or(0);
    extras
        .iter()
        .map(|&wide| {
            let origin = (left, top);
            left += wide;
            origin
        })
        .collect()
}

/// Let go of what was made here and is there no longer: a display the system has dropped (its
/// window server started again, say) is not one to show anybody.
fn forget_gone(state: &mut State, main: MainThreadMarker) {
    if state.display.as_ref().is_some_and(|display| !is_listed(display.display_id)) {
        error!("display: the one made for the viewer has gone by itself");
        remove_now(state, main);
    }
    state.extras.retain(|number, extra| {
        let there = is_listed(extra.display.display_id);
        if !there {
            error!("display: screen {number} has gone by itself");
        }
        there
    });
}

// MARK: The arrangement

/// Where a display is, how wide, and which one it mirrors (0 if none).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Placed {
    id: u32,
    left: i32,
    top: i32,
    wide: i32,
    mirrors: u32,
}

fn placed(ids: &[CGDirectDisplayID]) -> Vec<Placed> {
    ids.iter()
        .map(|&id| {
            let bounds = CGDisplayBounds(id);
            Placed {
                id,
                left: bounds.origin.x as i32,
                top: bounds.origin.y as i32,
                wide: bounds.size.width as i32,
                mirrors: CGDisplayMirrorsDisplay(id),
            }
        })
        .collect()
}

/// What has to change for the displays to be as they are to be. Nothing, when they are.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Arrangement {
    /// The display that is to become the main one, if another is.
    desktop: Option<u32>,
    /// Displays that are to show a picture of their own.
    part: Vec<u32>,
    /// Displays that are to show the desktop's picture, and which that is.
    follow: Vec<u32>,
    leader: u32,
    /// Displays that are to be somewhere else: left edge and top. The main one is at 0, 0.
    origins: Vec<(u32, i32, i32)>,
}

impl Arrangement {
    fn is_empty(&self) -> bool {
        self.desktop.is_none() && self.part.is_empty() && self.follow.is_empty() && self.origins.is_empty()
    }

    fn what_is_wrong(&self) -> &'static str {
        if self.desktop.is_some() {
            "another display is the main one"
        } else if !self.part.is_empty() || !self.follow.is_empty() {
            "the displays don't mirror each other as they should"
        } else {
            "the screens aren't where they should be"
        }
    }

    /// Ask the system for it. Main thread (the only one that has a state to work it out from).
    fn apply(&self) -> bool {
        let mut config: CGDisplayConfigRef = ptr::null_mut();
        // SAFETY: `config` is a place for the configuration begun here; it is used only if one
        // was begun, and completed (which ends it) once.
        unsafe {
            if CGBeginDisplayConfiguration(&mut config) != CGError::Success {
                return false;
            }
            for &id in &self.part {
                CGConfigureDisplayMirrorOfDisplay(config, id, kCGNullDirectDisplay);
            }
            for &(id, left, top) in &self.origins {
                CGConfigureDisplayOrigin(config, id, left, top);
            }
            for &id in &self.follow {
                CGConfigureDisplayMirrorOfDisplay(config, id, self.leader);
            }
            // For this app only: the arrangement is the user's again the moment the app goes away, however it goes.
            CGCompleteDisplayConfiguration(config, CGConfigureOption::ForAppOnly) == CGError::Success
        }
    }
}

/// How the displays that are there (`displays`) are to be arranged, as what has to change.
///
/// `desktop`: the one that is to be the desktop, if there is one that should be. `followed`:
/// whether the displays that are not made here are to show its picture (it was made for a viewer,
/// on a Mac that has a monitor). `extras`: the screens beside it, in the order of their numbers.
/// `main`: the main display now.
fn arrangement(desktop: Option<u32>, followed: bool, extras: &[u32], main: u32, displays: &[Placed]) -> Arrangement {
    let mut wanted = Arrangement::default();
    let find = |id: u32| displays.iter().find(|display| display.id == id);
    let extras: Vec<&Placed> = extras.iter().filter_map(|&id| find(id)).collect();
    let is_extra = |id: u32| extras.iter().any(|extra| extra.id == id);
    let desktop = desktop.and_then(find);

    // A screen beside the desktop has a picture of its own, and is nobody else's; so has the
    // desktop, if it was made to be one others follow.
    for display in displays {
        let of_its_own = is_extra(display.id) || desktop.is_some_and(|desktop| followed && desktop.id == display.id);
        if display.mirrors != 0 && (of_its_own || is_extra(display.mirrors)) {
            wanted.part.push(display.id);
        }
    }
    if let Some(desktop) = desktop.filter(|_| followed) {
        wanted.leader = desktop.id;
        wanted.follow = displays
            .iter()
            .filter(|display| display.id != desktop.id && !is_extra(display.id) && display.mirrors != desktop.id)
            .map(|display| display.id)
            .collect();
    }

    // The main display is the one at 0, 0: everything moves by as much as takes the desktop
    // there. (One that mirrors another is where that one is, and takes no room of its own.)
    let (mut left, mut top) = (0, 0);
    if let Some(desktop) = desktop
        && !shows_desktop(desktop.id, main, find(main).map_or(0, |main| main.mirrors))
    {
        wanted.desktop = Some(desktop.id);
        (left, top) = (desktop.left, desktop.top);
    }
    let mut others: Vec<&Placed> =
        displays.iter().filter(|display| !is_extra(display.id) && display.mirrors == 0 && !wanted.follow.contains(&display.id)).collect();
    others.sort_by_key(|display| desktop.is_none_or(|desktop| desktop.id != display.id) && display.id != main);
    let moved: Vec<(i32, i32, i32)> = others.iter().map(|display| (display.left - left, display.top - top, display.wide)).collect();
    let widths: Vec<i32> = extras.iter().map(|extra| extra.wide).collect();
    let places = others.iter().zip(moved.iter().map(|&(left, top, _)| (left, top)));
    let beside = extra_origins(&moved, &widths);
    for (display, (left, top)) in places.chain(extras.iter().zip(beside)) {
        if (display.left, display.top) != (left, top) || (wanted.desktop == Some(display.id)) {
            wanted.origins.push((display.id, left, top));
        }
    }
    wanted
}

/// `arrangement`, of the displays as they are now and what has been made here.
fn wanted_arrangement(state: &State, displays: &[Placed]) -> Arrangement {
    let extras: Vec<u32> = state.extras.values().map(|extra| extra.display.display_id).collect();
    let main = CGMainDisplayID();
    let made = state.display.as_ref().map(|display| display.display_id);
    let own: Vec<&Placed> = displays.iter().filter(|display| Some(display.id) != made && !extras.contains(&display.id)).collect();
    let alone = HostDisplayManager::shared().leaves_other_displays_alone();
    let (desktop, followed) = desktop_of(made, main, &own, alone);
    arrangement(desktop, followed, &extras, main, displays)
}

/// Which display is to be the desktop, and whether the Mac's own are to follow it: the one made
/// for a viewer, and otherwise one of its own (`own`), the one that is it already if one is. A
/// screen beside the desktop never is, unless it is all there is.
fn desktop_of(made: Option<u32>, main: u32, own: &[&Placed], leaves_own_alone: bool) -> (Option<u32>, bool) {
    if let Some(made) = made
        && (!leaves_own_alone || own.is_empty())
    {
        return (Some(made), !own.is_empty());
    }
    let already = own.iter().find(|display| display.id == main);
    let first = already.or_else(|| own.iter().find(|display| display.mirrors == 0));
    (first.map(|display| display.id), false)
}

// MARK: Sessions

/// How far `prepare` got in its first step on the main thread.
enum Begun {
    /// That was all: the display to show (`None`: this Mac's own).
    Decided(Option<CGDirectDisplayID>),
    /// This Mac's own is to be shown, and the display made earlier has to go first. `shown`: this
    /// session is being shown it now.
    RemovingToShowOwn { shown: bool },
    /// The display made earlier has been given a new shape, and has to settle.
    Reshaping { id: CGDirectDisplayID, shape: Shape },
    /// A display of this shape is to be made.
    Making(Shape),
}

fn begin(state: &mut State, request: &VideoRequest, session: u64, main: MainThreadMarker) -> Begun {
    watch_for_monitors(state, main);
    forget_gone(state, main);
    let others = other_displays(state);
    // One that failed to become the desktop a moment ago would again.
    let given_up = state.given_up_until.is_some_and(|until| Instant::now() < until);
    let can_make = virtual_displays_available() && !given_up;
    let wanted = shape_wanted(request, can_make, || host_has_own_monitor(&others));
    let existing = state.display.as_ref().map(|display| display.shape);
    let step = first_step(wanted, existing, state.users.contains(&session));
    match step {
        FirstStep::ShowOwn | FirstStep::RemoveThenShowOwn { .. } => {
            info!(
                "display: showing this Mac's own ({}; asked for {:?}, can make one: {can_make}, viewer scale {})",
                describe_all(&others),
                request.display,
                request.viewport_scale,
            );
        }
        FirstStep::Keep | FirstStep::Reshape(_) | FirstStep::Make(_) => state.removal = None,
    }
    match step {
        FirstStep::ShowOwn => Begun::Decided(None),
        FirstStep::RemoveThenShowOwn { shown } => Begun::RemovingToShowOwn { shown },
        FirstStep::Keep | FirstStep::Reshape(_) => {
            let Some(existing) = state.display.as_mut() else { return Begun::Decided(None) };
            let id = existing.display_id;
            if let FirstStep::Reshape(shape) = step {
                if !existing.apply(shape, main) {
                    error!("display: could not change the viewer's display to {shape:?}; showing this Mac's own");
                    return Begun::Decided(None);
                }
                return Begun::Reshaping { id, shape };
            }
            state.users.insert(session);
            Begun::Decided(Some(id))
        }
        FirstStep::Make(shape) => {
            info!("display: making one for the viewer ({shape:?}); this Mac has {}", describe_all(&others));
            Begun::Making(shape)
        }
    }
}

/// The rest of `prepare` when there is no display yet (and `will_switch` has been called).
fn make(shape: Shape, session: u64, began: Instant) -> Option<CGDirectDisplayID> {
    let id = main_step(move |state, main| {
        let Some(fresh) = VirtualDisplay::new(shape, DESKTOP_SERIAL, main) else {
            error!("display: could not make a display for the viewer; showing this Mac's own");
            return None;
        };
        let id = fresh.display_id;
        set_current(state, Some(fresh), main);
        Some(id)
    })?;
    settle(id);

    /// How the new display came up.
    enum CameUp {
        /// Not as asked: it has been removed (if it was still there to remove).
        Wrong(Option<CGDirectDisplayID>),
        /// As asked, with nothing else to see to.
        Ready,
        /// As asked, and these other displays have been told to show its picture.
        Mirrored(Vec<CGDirectDisplayID>),
    }
    let came_up = main_step(move |state, main| {
        if !state.made(id).is_some_and(|fresh| fresh.has_wanted_size()) {
            error!(
                "display: the display made for the viewer did not come up as asked ({}); showing this Mac's own",
                describe(id)
            );
            return CameUp::Wrong(remove(state, main));
        }
        // The viewer has to be looking at the desktop, not at an empty extra screen beside it:
        // that the new display is the main one is seen to next (`put_in_order`), whatever else is
        // there. What this Mac has of its own shows the same picture for as long as the viewer stays.
        let remaining = other_displays(state);
        if !remaining.is_empty() && !HostDisplayManager::shared().leaves_other_displays_alone() {
            mirror(state, &remaining, id, main);
            return CameUp::Mirrored(remaining);
        }
        finish(state, id, &remaining, session, began, main);
        CameUp::Ready
    });
    let remaining = match came_up {
        CameUp::Wrong(removed) => {
            wait_for_own_desktop(removed);
            return None;
        }
        CameUp::Ready => return Some(id),
        CameUp::Mirrored(remaining) => remaining,
    };

    thread::sleep(Duration::from_millis(400));
    settle(id);
    let followed = main_step(move |state, main| {
        if !state.made(id).is_some_and(|fresh| fresh.has_wanted_size()) {
            error!("display: the one made for the viewer changed as the others followed it ({}); showing this Mac's own", describe(id));
            return Err(remove(state, main));
        }
        finish(state, id, &remaining, session, began, main);
        Ok(())
    });
    match followed {
        Ok(()) => Some(id),
        Err(removed) => {
            wait_for_own_desktop(removed);
            None
        }
    }
}

/// The display made for `session`'s viewer is up.
fn finish(
    state: &mut State,
    id: CGDirectDisplayID,
    remaining: &[CGDirectDisplayID],
    session: u64,
    began: Instant,
    main: MainThreadMarker,
) {
    watch_for_monitors(state, main);
    info!(
        "display: made {} in {:.0} ms; also present: {}",
        describe(id),
        milliseconds_since(began),
        describe_all(remaining)
    );
    state.users.insert(session);
}

fn remove_now(state: &mut State, main: MainThreadMarker) {
    state.removal = None;
    if state.display.is_none() {
        return;
    }
    // Give the other displays their own picture back before the one they follow goes away.
    if !state.mirrored.is_empty() {
        let mut config: CGDisplayConfigRef = ptr::null_mut();
        // SAFETY: `config` is a place for the configuration begun here; it is used only if one
        // was begun, and completed (which ends it) once.
        unsafe {
            if CGBeginDisplayConfiguration(&mut config) == CGError::Success {
                for &id in &state.mirrored {
                    if is_listed(id) {
                        CGConfigureDisplayMirrorOfDisplay(config, id, kCGNullDirectDisplay);
                    }
                }
                CGCompleteDisplayConfiguration(config, CGConfigureOption::ForAppOnly);
            }
        }
        state.mirrored.clear();
    }
    set_current(state, None, main); // the last reference: the display goes with it
    info!("display: removed the display made for the viewer");
}

/// Remove the display, if there is one, and say which it was: the first half of removing it and
/// waiting until this Mac's own is the desktop again (`wait_for_own_desktop` is the other, and is
/// not for the main thread).
fn remove(state: &mut State, main: MainThreadMarker) -> Option<CGDirectDisplayID> {
    let old = state.display.as_ref()?.display_id;
    remove_now(state, main);
    Some(old)
}

/// After `remove`: wait until this Mac's own is the desktop again (with no monitor attached, the
/// system brings its stand-in back a moment after the last display goes).
fn wait_for_own_desktop(removed: Option<CGDirectDisplayID>) {
    let Some(old) = removed else { return };
    for _ in 0..100 {
        let back = on_main_sync(move || {
            own_desktop_is_back(old, is_listed(old), CGMainDisplayID(), listed_displays().len())
        });
        if back {
            return;
        }
        thread::sleep(Duration::from_millis(20));
    }
}

/// After a screen beside the desktop was let go of: wait until the system has taken it away.
fn wait_until_gone(id: CGDirectDisplayID) {
    for _ in 0..100 {
        if on_main_sync(move || !is_listed(id)) {
            return;
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn mirror(state: &mut State, others: &[CGDirectDisplayID], master: CGDirectDisplayID, _main: MainThreadMarker) {
    let mut config: CGDisplayConfigRef = ptr::null_mut();
    // SAFETY: `config` is a place for the configuration begun here; it is used only if one was
    // begun, and completed (which ends it) once.
    let done = unsafe {
        if CGBeginDisplayConfiguration(&mut config) != CGError::Success {
            return;
        }
        for &id in others {
            CGConfigureDisplayMirrorOfDisplay(config, id, master);
        }
        // For this app only: the arrangement is the user's again the moment the app goes away, however it goes.
        CGCompleteDisplayConfiguration(config, CGConfigureOption::ForAppOnly) == CGError::Success
    };
    if done {
        state.mirrored = others.to_vec();
    } else {
        error!("display: could not make the other displays follow the viewer's");
    }
}

/// Wait for the window server to bring the display up in the mode asked for (normally a few tens
/// of milliseconds). If it has had time to and is in another of the modes on offer — the same
/// size at one pixel per point, or 60 Hz — switch it; and once more, later, if that didn't take.
fn settle(id: CGDirectDisplayID) {
    let mut nudges = 0;
    for attempt in 0..150 {
        let nudge = nudge_is_due(nudges, attempt);
        let (settled, nudged) = main_step(move |state, main| match state.made(id) {
            // The manager has let go of it meanwhile: there is nothing left to wait for.
            None => (true, false),
            Some(display) if display.is_settled() => (true, false),
            Some(display) => (false, nudge && display.select_wanted_mode(main)),
        });
        if settled {
            return;
        }
        if nudged {
            nudges += 1;
        }
        thread::sleep(Duration::from_millis(15));
    }
}

// MARK: A monitor is plugged in

/// A display kept between sessions because this Mac had no monitor must not stay once it gets
/// one: it would be an invisible second screen for windows to get lost on.
fn watch_for_monitors(state: &mut State, _main: MainThreadMarker) {
    if state.watching {
        return;
    }
    state.watching = true;
    // SAFETY: the callback is a function that is there for as long as the program is, takes no
    // context, and lets no panic out.
    unsafe { CGDisplayRegisterReconfigurationCallback(Some(displays_reconfigured), ptr::null_mut()) };
}

/// What CoreGraphics calls, once before and once after each change to a display. (Unsafe only
/// because that is the type a callback has: nothing it is given is touched.)
unsafe extern "C-unwind" fn displays_reconfigured(
    _display: CGDirectDisplayID,
    flags: CGDisplayChangeSummaryFlags,
    _user_info: *mut c_void,
) {
    // A panic must not unwind into CoreGraphics.
    let _ = catch_unwind(|| {
        if flags.contains(CGDisplayChangeSummaryFlags::BeginConfigurationFlag) {
            return;
        }
        later_on_main(Duration::ZERO, |state, _| displays_changed(state));
    });
}

fn displays_changed(state: &mut State) {
    // (A look still waiting from an earlier change is called off: this one's number replaces its.)
    let number = state.next_timer();
    state.review = Some(number);
    // Let the arrangement settle first.
    later_on_main(REVIEW_DELAY, move |state, _| {
        if state.review == Some(number) {
            state.review = None;
            // It waits for its turn, and for the system: not here.
            thread::spawn(|| HostDisplayManager::shared().look_again());
        }
    });
}

/// What was made here and is shown to nobody goes, if this Mac has a monitor.
fn remove_what_a_monitor_replaces(state: &mut State, main: MainThreadMarker) {
    let desktop_idle = state.display.is_some() && state.users.is_empty() && state.removal.is_none();
    let extra_idle = |extra: &Extra| extra.users.is_empty() && extra.removal.is_none();
    if !desktop_idle && !state.extras.values().any(extra_idle) {
        return;
    }
    let others = other_displays(state);
    if !host_has_own_monitor(&others) {
        return;
    }
    info!("display: this Mac has a monitor now ({})", describe_all(&others));
    state.extras.retain(|_, extra| !extra_idle(extra));
    if desktop_idle {
        remove_now(state, main);
    }
}

#[cfg(test)]
mod tests {
    use objc2::encode::{Encode, Encoding};
    use objc2::runtime::{Bool, Sel};

    use super::*;

    fn shape(points_wide: usize, points_high: usize, hi_dpi: bool, refresh_rate: usize) -> Shape {
        Shape { points_wide, points_high, hi_dpi, refresh_rate }
    }

    fn request(choice: RemoteDisplayChoice, width: u16, height: u16, scale: u8, fps: u8) -> VideoRequest {
        let mut request = VideoRequest::new(width, height);
        request.display = choice;
        request.viewport_scale = scale;
        request.max_fps = fps;
        request
    }

    const BUILT_IN: Attached = Attached { built_in: true, vendor: 0x610 };
    const MONITOR: Attached = Attached { built_in: false, vendor: 0x10AC };
    const STAND_IN: Attached = Attached { built_in: false, vendor: UNKNOWN_VENDOR };
    const NAMELESS: Attached = Attached { built_in: false, vendor: 0 };

    fn never() -> bool {
        panic!("the graphics hardware should not have been asked")
    }

    #[test]
    fn constants_are_the_swifts() {
        assert_eq!((MAX_PIXELS_WIDE, MAX_PIXELS_HIGH), (7680, 4320));
        assert_eq!(VENDOR_ID, u32::from_be_bytes([0, 0, b'R', b'M']));
        assert_eq!(UNKNOWN_VENDOR, u32::from_be_bytes(*b"unkn"));
        assert_eq!(LINGER, Duration::from_secs(20));
        assert_eq!(REVIEW_DELAY, Duration::from_secs_f64(1.5));
        assert_eq!(DISPLAY_NAME, "RemoteMac Display");
    }

    #[test]
    fn screens_beside_the_desktop_go_in_a_row_to_its_right() {
        // A desktop of 1512 points: the first screen starts where it ends, the next where
        // that one does.
        assert_eq!(extra_origins(&[(0, 0, 1512)], &[1920, 1280]), vec![(1512, 0), (3432, 0)]);
        // A Mac with a monitor to the left of its desktop and one above and to the right: the
        // screens go past the rightmost, level with the desktop.
        assert_eq!(extra_origins(&[(0, 0, 1512), (-2560, 0, 2560), (1512, -400, 1920)], &[1920]), vec![(3432, 0)]);
        // Nothing else there (the screen is all this Mac has): it is the desktop's place.
        assert_eq!(extra_origins(&[], &[1920, 1920]), vec![(0, 0), (1920, 0)]);
        assert_eq!(extra_origins(&[(0, 0, 1512)], &[]), vec![]);
    }

    fn at(id: u32, left: i32, wide: i32) -> Placed {
        Placed { id, left, top: 0, wide, mirrors: 0 }
    }

    /// `displays` once the system has done all that `wanted` says, and the main one.
    fn done(wanted: &Arrangement, displays: &[Placed]) -> (u32, Vec<Placed>) {
        let mut displays = displays.to_vec();
        for display in &mut displays {
            if wanted.part.contains(&display.id) {
                display.mirrors = 0;
            }
            if let Some(&(_, left, top)) = wanted.origins.iter().find(|(id, ..)| *id == display.id) {
                (display.left, display.top) = (left, top);
            }
            if wanted.follow.contains(&display.id) {
                display.mirrors = wanted.leader;
            }
        }
        let main = displays.iter().find(|display| (display.left, display.top) == (0, 0) && display.mirrors == 0);
        (main.expect("something at 0, 0").id, displays)
    }

    #[test]
    fn a_desktop_made_beside_a_screen_that_was_there_first_becomes_the_main_display() {
        // What went wrong: screen 1 (20) was left as all this Mac had, so it is the main display
        // and has the windows, and the desktop made for the next viewer (10) is an empty one.
        let displays = [at(20, 0, 1920), at(10, 1920, 1512)];
        let wanted = arrangement(Some(10), false, &[20], 20, &displays);
        assert_eq!(wanted.desktop, Some(10));
        assert_eq!(wanted.origins, vec![(10, 0, 0), (20, 1512, 0)]);
        let (main, displays) = done(&wanted, &displays);
        assert_eq!(main, 10);
        assert!(arrangement(Some(10), false, &[20], main, &displays).is_empty());
    }

    #[test]
    fn displays_in_order_are_left_as_they_are() {
        assert!(arrangement(Some(10), false, &[20, 21], 10, &[at(10, 0, 1512), at(20, 1512, 1920), at(21, 3432, 1920)]).is_empty());
        // No desktop that should be one: the screens have the place to themselves.
        assert!(arrangement(None, false, &[20], 20, &[at(20, 0, 1920)]).is_empty());
        // This Mac's own monitors, arranged as somebody likes them, with nothing made.
        assert!(arrangement(Some(1), false, &[], 1, &[at(1, 0, 1512), at(2, -2560, 2560)]).is_empty());
        // The Mac's own mirror the one made: either may be called the main one.
        let follower = Placed { mirrors: 10, ..at(1, 0, 1512) };
        assert!(arrangement(Some(10), true, &[], 1, &[at(10, 0, 1512), follower]).is_empty());
    }

    #[test]
    fn a_macs_own_monitors_keep_their_places_around_the_desktop() {
        // The screen beside it took the main display's place from a monitor: the monitor has it
        // back, with the other one still to its left and the screen past everything.
        let displays = [at(20, 0, 1920), at(1, 1920, 1512), at(2, -640, 640)];
        let wanted = arrangement(Some(1), false, &[20], 20, &displays);
        let (main, displays) = done(&wanted, &displays);
        assert_eq!(main, 1);
        assert_eq!(displays, [at(20, 1512, 1920), at(1, 0, 1512), at(2, -2560, 640)]);
        assert!(arrangement(Some(1), false, &[20], main, &displays).is_empty());
    }

    #[test]
    fn a_screen_beside_the_desktop_mirrors_nothing_and_is_not_mirrored() {
        // The system remembered an arrangement in which they were one picture, either way round.
        for (screen, desktop) in [(Placed { mirrors: 10, ..at(20, 0, 1512) }, at(10, 0, 1512)), (at(20, 0, 1920), Placed { mirrors: 20, ..at(10, 0, 1920) })] {
            let mut displays = vec![screen, desktop];
            let mut main = if screen.mirrors == 0 { 20 } else { 10 };
            // (Parted, they are where they were: it takes a second look to move them apart.)
            for _ in 0..3 {
                let wanted = arrangement(Some(10), false, &[20], main, &displays);
                displays = displays
                    .iter()
                    .map(|display| {
                        let moved = wanted.origins.iter().find(|(id, ..)| *id == display.id);
                        let (left, top) = moved.map_or((display.left, display.top), |&(_, left, top)| (left, top));
                        Placed { left, top, mirrors: if wanted.part.contains(&display.id) { 0 } else { display.mirrors }, ..*display }
                    })
                    .collect();
                main = wanted.desktop.unwrap_or(main);
            }
            assert_eq!(main, 10);
            assert!(displays.iter().all(|display| display.mirrors == 0), "{displays:?}");
            assert!(arrangement(Some(10), false, &[20], main, &displays).is_empty(), "{displays:?}");
        }
    }

    #[test]
    fn a_monitor_plugged_in_follows_the_desktop_a_viewer_is_shown() {
        let displays = [at(1, 0, 2560), at(10, 2560, 1512), at(20, 4072, 1920)];
        let wanted = arrangement(Some(10), true, &[20], 1, &displays);
        assert_eq!((wanted.leader, wanted.follow.as_slice()), (10, [1].as_slice()));
        let (main, displays) = done(&wanted, &displays);
        assert_eq!(main, 10);
        assert!(arrangement(Some(10), true, &[20], main, &displays).is_empty());
    }

    #[test]
    fn the_desktop_is_the_one_made_or_else_the_macs_own() {
        let (one, two) = (at(1, 0, 1512), at(2, 1512, 2560));
        // No monitor: the one made, with nothing to follow it.
        assert_eq!(desktop_of(Some(10), 20, &[], false), (Some(10), false));
        assert_eq!(desktop_of(Some(10), 1, &[&one], false), (Some(10), true));
        // Trying things out with the Mac's own left alone.
        assert_eq!(desktop_of(Some(10), 1, &[&one], true), (Some(1), false));
        assert_eq!(desktop_of(Some(10), 10, &[], true), (Some(10), false));
        // None made: whichever of its own is the main one already, or the first.
        assert_eq!(desktop_of(None, 2, &[&one, &two], false), (Some(2), false));
        assert_eq!(desktop_of(None, 20, &[&one, &two], false), (Some(1), false));
        assert_eq!(desktop_of(None, 20, &[], false), (None, false));
    }

    #[test]
    fn a_display_on_its_way_out_is_not_one_of_the_macs_own() {
        let mut going = vec![20, 99];
        assert_eq!(without_going(&[10, 20], &mut going), [10]);
        // Gone, it is forgotten: the number is anybody's again.
        assert_eq!(without_going(&[10], &mut going), [10]);
        assert!(going.is_empty());
        assert_eq!(without_going(&[10, 20], &mut going), [10, 20]);
    }

    #[test]
    fn a_screen_beside_the_desktop_is_one_of_the_few_there_can_be() {
        assert_eq!(MOST_EXTRA_SCREENS, 3);
        assert!(can_hold(EXTRA_TO_BEGIN_WITH));
        let manager = HostDisplayManager::shared();
        // The desktop is not a screen beside itself, and there are no more than the most.
        // (Neither gets as far as the main thread, which no test runs.)
        assert_eq!(manager.prepare_extra(0, None, 1), None);
        assert_eq!(manager.prepare_extra(MOST_EXTRA_SCREENS + 1, None, 1), None);
        assert_eq!(manager.extra_id(1), 0);
    }

    #[test]
    fn a_mac_with_nothing_attached_has_no_monitor() {
        assert!(!has_own_monitor(&[], never));
    }

    #[test]
    fn a_built_in_display_is_a_monitor_whatever_else_is_there() {
        assert!(has_own_monitor(&[BUILT_IN], never));
        assert!(has_own_monitor(&[STAND_IN, BUILT_IN], never));
        // Even one that names no maker.
        assert!(has_own_monitor(&[Attached { built_in: true, vendor: 0 }], never));
    }

    #[test]
    fn displays_that_name_no_maker_are_stand_ins() {
        assert!(!has_own_monitor(&[STAND_IN], never));
        assert!(!has_own_monitor(&[NAMELESS], never));
        assert!(!has_own_monitor(&[STAND_IN, NAMELESS], never));
    }

    #[test]
    fn a_single_named_display_is_a_monitor_unless_the_graphics_say_nothing_is_plugged_in() {
        assert!(has_own_monitor(&[MONITOR], || false));
        assert!(!has_own_monitor(&[MONITOR], || true));
    }

    #[test]
    fn several_displays_with_a_named_one_among_them_are_monitors_without_asking_the_graphics() {
        assert!(has_own_monitor(&[MONITOR, MONITOR], never));
        assert!(has_own_monitor(&[MONITOR, STAND_IN], never));
    }

    #[test]
    fn the_hosts_own_display_is_shown_when_asked_for() {
        let request = request(RemoteDisplayChoice::HostsOwn, 2880, 1800, 2, 120);
        assert_eq!(shape_wanted(&request, true, never), None);
    }

    #[test]
    fn a_matched_display_is_made_whatever_the_host_has() {
        let request = request(RemoteDisplayChoice::Matched, 2880, 1800, 2, 120);
        assert_eq!(shape_wanted(&request, true, never), Some(shape(1440, 900, true, 120)));
    }

    #[test]
    fn automatic_makes_a_display_only_for_a_host_with_no_monitor() {
        let request = request(RemoteDisplayChoice::Automatic, 2880, 1800, 2, 60);
        assert_eq!(shape_wanted(&request, true, || true), None);
        assert_eq!(shape_wanted(&request, true, || false), Some(shape(1440, 900, true, 60)));
    }

    #[test]
    fn nothing_is_made_where_nothing_can_be() {
        let request = request(RemoteDisplayChoice::Matched, 2880, 1800, 2, 120);
        assert_eq!(shape_wanted(&request, false, never), None);
        let request = request_with(request, RemoteDisplayChoice::Automatic);
        assert_eq!(shape_wanted(&request, false, || false), None);
    }

    fn request_with(mut request: VideoRequest, choice: RemoteDisplayChoice) -> VideoRequest {
        request.display = choice;
        request
    }

    #[test]
    fn nothing_is_made_for_a_viewer_that_does_not_say_how_sharp_its_screen_is() {
        // An older viewer: no scale.
        let request = request(RemoteDisplayChoice::Matched, 2880, 1800, 0, 60);
        assert_eq!(shape_wanted(&request, true, never), None);
        // Or a window too small to say anything by.
        let request = request_with(VideoRequest::new(32, 32), RemoteDisplayChoice::Matched);
        assert_eq!(shape_wanted(&request, true, never), None);
    }

    #[test]
    fn the_shape_wanted_is_within_what_a_display_here_can_hold() {
        for (width, height, scale, fps) in
            [(2880, 1800, 2, 120), (1280, 720, 1, 60), (200, 200, 2, 30), (16000, 9000, 2, 240), (16000, 2000, 1, 90)]
        {
            let request = request(RemoteDisplayChoice::Matched, width, height, scale, fps);
            let wanted = shape_wanted(&request, true, never).expect("a shape");
            assert!(can_hold(wanted), "{wanted:?}");
        }
    }

    #[test]
    fn the_first_step_follows_what_is_wanted_and_what_is_there() {
        let a = shape(1440, 900, true, 120);
        let b = shape(1440, 900, true, 60);
        assert_eq!(first_step(None, None, false), FirstStep::ShowOwn);
        assert_eq!(first_step(None, None, true), FirstStep::ShowOwn);
        assert_eq!(first_step(None, Some(a), false), FirstStep::RemoveThenShowOwn { shown: false });
        assert_eq!(first_step(None, Some(a), true), FirstStep::RemoveThenShowOwn { shown: true });
        assert_eq!(first_step(Some(a), Some(a), false), FirstStep::Keep);
        assert_eq!(first_step(Some(a), Some(a), true), FirstStep::Keep);
        assert_eq!(first_step(Some(b), Some(a), true), FirstStep::Reshape(b));
        assert_eq!(first_step(Some(b), Some(a), false), FirstStep::Reshape(b));
        assert_eq!(first_step(Some(a), None, false), FirstStep::Make(a));
    }

    #[test]
    fn sixty_hertz_is_offered_beside_a_faster_rate() {
        assert_eq!(mode_rates(120), [120, 60]);
        assert_eq!(mode_rates(90), [90, 60]);
        assert_eq!(mode_rates(60), [60]);
    }

    #[test]
    fn a_display_holds_what_fits_in_its_pixels_and_is_big_enough_to_use() {
        assert!(can_hold(shape(3840, 2160, true, 60)));
        assert!(!can_hold(shape(3841, 2160, true, 60)));
        assert!(!can_hold(shape(3840, 2161, true, 60)));
        assert!(can_hold(shape(7680, 4320, false, 60)));
        assert!(!can_hold(shape(7682, 4320, false, 60)));
        assert!(can_hold(shape(320, 200, false, 60)));
        assert!(!can_hold(shape(319, 200, false, 60)));
        assert!(!can_hold(shape(320, 199, false, 60)));
    }

    #[test]
    fn the_panel_claimed_has_110_points_to_the_inch() {
        let (width, height) = panel_millimetres(shape(1100, 550, true, 60));
        assert!((width - 254.0).abs() < 1e-9 && (height - 127.0).abs() < 1e-9, "{width} x {height}");
        let (width, height) = panel_millimetres(shape(1440, 900, false, 60));
        assert_eq!((width, height), (1440.0 * 25.4 / 110.0, 900.0 * 25.4 / 110.0));
    }

    #[test]
    fn a_mode_is_judged_by_size_and_sharpness_and_then_by_rate() {
        let wanted = shape(1440, 900, true, 120);
        let exact =
            Mode { points_wide: 1440, points_high: 900, pixels_wide: 2880, pixels_high: 1800, refresh_rate: 120.0 };
        assert!(exact.has_size_of(wanted) && exact.is(wanted));
        let slower = Mode { refresh_rate: 60.0, ..exact };
        assert!(slower.has_size_of(wanted) && !slower.is(wanted));
        let nearly = Mode { refresh_rate: 119.88, ..exact };
        assert!(nearly.is(wanted));
        let off_by_one = Mode { refresh_rate: 121.0, ..exact };
        assert!(!off_by_one.is(wanted));
        // The plain variant of the same size: one pixel per point.
        let plain = Mode { pixels_wide: 1440, pixels_high: 900, ..exact };
        assert!(!plain.has_size_of(wanted) && !plain.is(wanted));
        // Twice the size at one pixel per point: what comes up when the panel claimed is wrong.
        let doubled = Mode { points_wide: 2880, points_high: 1800, ..exact };
        assert!(!doubled.has_size_of(wanted));
        let shorter = Mode { points_high: 899, ..exact };
        assert!(!shorter.has_size_of(wanted));
    }

    #[test]
    fn a_display_that_does_not_settle_is_nudged_twice() {
        // The loop of `settle`, with a display that never settles and takes every nudge.
        let mut nudges = 0;
        let mut nudged_at = Vec::new();
        for attempt in 0..150 {
            if nudge_is_due(nudges, attempt) {
                nudges += 1;
                nudged_at.push(attempt);
            }
        }
        assert_eq!(nudged_at, [8, 58]);
        // One that isn't on offer yet is asked for again at every look until it is.
        assert!(nudge_is_due(0, 8) && nudge_is_due(0, 9) && nudge_is_due(0, 149));
        assert!(!nudge_is_due(0, 7) && !nudge_is_due(1, 57) && !nudge_is_due(2, 149));
    }

    #[test]
    fn the_made_display_is_the_desktop_when_it_is_main_or_main_mirrors_it() {
        assert!(shows_desktop(7, 7, 0));
        assert!(shows_desktop(7, 1, 7));
        assert!(!shows_desktop(7, 1, 0));
        assert!(!shows_desktop(7, 1, 2));
    }

    #[test]
    fn the_hosts_own_desktop_is_back_when_the_old_display_has_gone_and_another_is_there() {
        assert!(own_desktop_is_back(7, false, 1, 1));
        assert!(!own_desktop_is_back(7, true, 1, 2));
        assert!(!own_desktop_is_back(7, false, 7, 1));
        assert!(!own_desktop_is_back(7, false, 1, 0));
    }

    #[test]
    fn a_timer_is_called_off_by_taking_its_number_away() {
        let mut state = State {
            display: None,
            extras: BTreeMap::new(),
            users: HashSet::new(),
            mirrored: Vec::new(),
            removal: None,
            review: None,
            timers: 0,
            watching: false,
            sharing: true,
            failed_looks: 0,
            given_up_until: None,
            trouble: None,
        };
        let first = state.next_timer();
        let second = state.next_timer();
        assert_ne!(first, second);
        state.removal = Some(second);
        assert_ne!(state.removal, Some(first));
        assert!(state.made(1).is_none());
    }

    // Stand-ins for the private classes, with the same methods taking the same types (see
    // `the_private_classes_take_what_they_are_sent`), that write down what they are sent: making
    // and reshaping a display runs here for real, short of there being a display.

    static SENT: Mutex<Vec<String>> = Mutex::new(Vec::new());
    static STAND_IN_ID: AtomicU32 = AtomicU32::new(0);
    static STAND_IN_APPLIES: AtomicBool = AtomicBool::new(true);
    static STAND_IN_MODES: AtomicBool = AtomicBool::new(true);

    fn note(line: String) {
        SENT.lock().unwrap_or_else(PoisonError::into_inner).push(line);
    }

    fn sent() -> Vec<String> {
        std::mem::take(&mut *SENT.lock().unwrap_or_else(PoisonError::into_inner))
    }

    objc2::define_class!(
        // SAFETY: NSObject asks nothing of its subclasses, and this one has no `Drop`.
        #[unsafe(super(NSObject))]
        #[name = "RemoteMacTestDisplayDescriptor"]
        struct StandInDescriptor;

        impl StandInDescriptor {
            #[unsafe(method(setName:))]
            fn set_name(&self, name: &NSString) {
                note(format!("descriptor name {name}"));
            }

            #[unsafe(method(setMaxPixelsWide:))]
            fn set_max_pixels_wide(&self, pixels: u32) {
                note(format!("descriptor maxPixelsWide {pixels}"));
            }

            #[unsafe(method(setMaxPixelsHigh:))]
            fn set_max_pixels_high(&self, pixels: u32) {
                note(format!("descriptor maxPixelsHigh {pixels}"));
            }

            #[unsafe(method(setSizeInMillimeters:))]
            fn set_size_in_millimeters(&self, size: CGSize) {
                note(format!("descriptor sizeInMillimeters {:.3} x {:.3}", size.width, size.height));
            }

            #[unsafe(method(setVendorID:))]
            fn set_vendor_id(&self, id: u32) {
                note(format!("descriptor vendorID {id:#x}"));
            }

            #[unsafe(method(setProductID:))]
            fn set_product_id(&self, id: u32) {
                note(format!("descriptor productID {id}"));
            }

            #[unsafe(method(setSerialNum:))]
            fn set_serial_num(&self, number: u32) {
                note(format!("descriptor serialNum {number}"));
            }

            #[unsafe(method(setQueue:))]
            fn set_queue(&self, queue: &AnyObject) {
                let main: &AnyObject = DispatchQueue::main().as_ref();
                note(format!("descriptor queue {}", if ptr::eq(queue, main) { "main" } else { "another" }));
            }
        }
    );

    objc2::define_class!(
        // SAFETY: NSObject asks nothing of its subclasses, and this one has no `Drop`.
        #[unsafe(super(NSObject))]
        #[name = "RemoteMacTestDisplayMode"]
        struct StandInMode;

        impl StandInMode {
            #[unsafe(method_id(initWithWidth:height:refreshRate:))]
            fn init_with(this: Allocated<Self>, width: u32, height: u32, refresh_rate: f64) -> Option<Retained<Self>> {
                note(format!("mode {width} x {height} at {refresh_rate}"));
                if STAND_IN_MODES.load(Ordering::SeqCst) {
                    let this = this.set_ivars(());
                    // SAFETY: NSObject's `init` takes nothing and gives the object back.
                    unsafe { msg_send![super(this), init] }
                } else {
                    None
                }
            }
        }
    );

    objc2::define_class!(
        // SAFETY: NSObject asks nothing of its subclasses, and this one has no `Drop`.
        #[unsafe(super(NSObject))]
        #[name = "RemoteMacTestDisplaySettings"]
        struct StandInSettings;

        impl StandInSettings {
            #[unsafe(method(setHiDPI:))]
            fn set_hi_dpi(&self, hi_dpi: u32) {
                note(format!("settings hiDPI {hi_dpi}"));
            }

            #[unsafe(method(setModes:))]
            fn set_modes(&self, modes: &NSArray) {
                let all_modes = modes.iter().all(|mode| mode.downcast_ref::<StandInMode>().is_some());
                note(format!("settings modes {}{}", modes.len(), if all_modes { "" } else { " (not all of them modes)" }));
            }
        }
    );

    objc2::define_class!(
        // SAFETY: NSObject asks nothing of its subclasses; `drop` only writes a line down.
        #[unsafe(super(NSObject))]
        #[name = "RemoteMacTestDisplay"]
        struct StandInDisplay;

        impl StandInDisplay {
            #[unsafe(method_id(initWithDescriptor:))]
            fn init_with(this: Allocated<Self>, descriptor: &AnyObject) -> Option<Retained<Self>> {
                let fitting = descriptor.downcast_ref::<StandInDescriptor>().is_some();
                note(format!("display initWithDescriptor{}", if fitting { "" } else { " (not a descriptor)" }));
                let this = this.set_ivars(());
                // SAFETY: NSObject's `init` takes nothing and gives the object back.
                unsafe { msg_send![super(this), init] }
            }

            #[unsafe(method(displayID))]
            fn display_id(&self) -> u32 {
                STAND_IN_ID.load(Ordering::SeqCst)
            }

            #[unsafe(method(applySettings:))]
            fn apply_settings(&self, settings: &AnyObject) -> bool {
                let fitting = settings.downcast_ref::<StandInSettings>().is_some();
                note(format!("display applySettings{}", if fitting { "" } else { " (not settings)" }));
                STAND_IN_APPLIES.load(Ordering::SeqCst)
            }
        }
    );

    impl Drop for StandInDisplay {
        fn drop(&mut self) {
            note("display gone".to_string());
        }
    }

    /// The descriptor and the settings a display is made with, the order they are put together in,
    /// and what becomes of the display's object when making it fails or it is let go.
    #[test]
    fn a_display_is_made_and_reshaped_with_what_the_swift_gives_it() {
        let classes = Classes {
            descriptor: StandInDescriptor::class(),
            settings: StandInSettings::class(),
            display: StandInDisplay::class(),
            mode: StandInMode::class(),
        };
        // SAFETY: not the main thread, but nothing here is the window server's: the stand-ins
        // don't mind which thread they are on. (What is made is taken apart again below rather
        // than dropped, which would wait for a main thread that isn't running anything.)
        let main = unsafe { MainThreadMarker::new_unchecked() };
        let let_go = |display: VirtualDisplay| drop(display.object.into_inner(main));
        let descriptor = [
            "descriptor name RemoteMac Display",
            "descriptor maxPixelsWide 7680",
            "descriptor maxPixelsHigh 4320",
            "descriptor sizeInMillimeters 332.509 x 207.818",
            "descriptor vendorID 0x524d",
            "descriptor productID 1",
            "descriptor serialNum 1",
            "descriptor queue main",
            "display initWithDescriptor",
        ];
        let sharp_and_fast = [
            "mode 1440 x 900 at 120",
            "mode 1440 x 900 at 60",
            "settings hiDPI 1",
            "settings modes 2",
            "display applySettings",
        ];
        let all = |parts: &[&[&str]]| parts.concat().iter().map(|line| line.to_string()).collect::<Vec<_>>();
        sent();

        // Made, with its ID read back from it.
        STAND_IN_ID.store(4242, Ordering::SeqCst);
        let mut display = VirtualDisplay::of(classes, shape(1440, 900, true, 120), DESKTOP_SERIAL, main).expect("a display");
        assert_eq!(sent(), all(&[&descriptor, &sharp_and_fast]));
        assert_eq!(display.display_id, 4242);
        assert_eq!(display.shape, shape(1440, 900, true, 120));

        // Reshaped: the same object is given new settings.
        assert!(display.apply(shape(1280, 800, false, 60), main));
        assert_eq!(sent(), ["mode 1280 x 800 at 60", "settings hiDPI 0", "settings modes 1", "display applySettings"]);
        assert_eq!(display.shape, shape(1280, 800, false, 60));

        // A shape it cannot hold is refused before anything is sent, and the shape it has stays.
        assert!(!display.apply(shape(7682, 4320, false, 60), main));
        assert!(!display.apply(shape(300, 200, false, 60), main));
        assert_eq!(sent(), [""; 0]);
        // So is one the system refuses, or whose modes cannot be made.
        STAND_IN_APPLIES.store(false, Ordering::SeqCst);
        assert!(!display.apply(shape(1440, 900, true, 120), main));
        assert_eq!(sent(), all(&[&sharp_and_fast]));
        STAND_IN_APPLIES.store(true, Ordering::SeqCst);
        STAND_IN_MODES.store(false, Ordering::SeqCst);
        assert!(!display.apply(shape(1440, 900, true, 120), main));
        assert_eq!(sent(), ["mode 1440 x 900 at 120"]);
        STAND_IN_MODES.store(true, Ordering::SeqCst);
        assert_eq!(display.shape, shape(1280, 800, false, 60));

        // Nothing else holds on to the object: letting go of it is the end of the display.
        let_go(display);
        assert_eq!(sent(), ["display gone"]);

        // A display whose settings are refused is not kept, nor one that comes up without an ID.
        STAND_IN_APPLIES.store(false, Ordering::SeqCst);
        assert!(VirtualDisplay::of(classes, shape(1440, 900, true, 120), DESKTOP_SERIAL, main).is_none());
        assert_eq!(sent(), all(&[&descriptor, &sharp_and_fast, &["display gone"]]));
        STAND_IN_APPLIES.store(true, Ordering::SeqCst);
        STAND_IN_ID.store(0, Ordering::SeqCst);
        assert!(VirtualDisplay::of(classes, shape(1440, 900, true, 120), DESKTOP_SERIAL, main).is_none());
        assert_eq!(sent(), all(&[&descriptor, &["display gone"]]));
        // Nor one of a shape that cannot be held (the Swift, too, makes it first and then finds out).
        STAND_IN_ID.store(4242, Ordering::SeqCst);
        assert!(VirtualDisplay::of(classes, shape(300, 200, false, 60), DESKTOP_SERIAL, main).is_none());
        let mut small = descriptor;
        small[3] = "descriptor sizeInMillimeters 69.273 x 46.182";
        assert_eq!(sent(), all(&[&small, &["display gone"]]));
    }

    // What follows reads the system (its classes, its displays) and changes nothing.

    fn expect_method(class: &AnyClass, selector: Sel, returns: &Encoding, takes: &[Encoding]) {
        let name = format!("-[{} {}]", class.name().to_string_lossy(), selector.name().to_string_lossy());
        let method = class.instance_method(selector).unwrap_or_else(|| panic!("{name} is missing"));
        let returned = method.return_type();
        let returned = returned.to_str().expect("an encoding in ASCII");
        assert!(returns.equivalent_to_str(returned), "{name} returns {returned}, not {returns}");
        // (The first two arguments are the receiver and the selector.)
        assert_eq!(method.arguments_count(), takes.len() + 2, "{name}");
        for (index, expected) in takes.iter().enumerate() {
            let taken = method.argument_type(index + 2).expect("an argument");
            let taken = taken.to_str().expect("an encoding in ASCII");
            assert!(expected.equivalent_to_str(taken), "{name} takes {taken} at {index}, not {expected}");
        }
    }

    /// Every message sent to the private classes, and every property set through key-value
    /// coding, against what the classes on this system say they take.
    #[test]
    fn the_private_classes_take_what_they_are_sent() {
        if !virtual_displays_available() {
            eprintln!("this system has no CGVirtualDisplay: nothing to check");
            return;
        }
        let classes = Classes::find().expect("the classes");
        assert!(is_ns_object(classes.display) && is_ns_object(classes.descriptor) && is_ns_object(classes.settings));
        let object = Encoding::Object;
        let number = u32::ENCODING;

        expect_method(classes.display, sel!(initWithDescriptor:), &object, std::slice::from_ref(&object));
        expect_method(classes.display, sel!(applySettings:), &Bool::ENCODING, std::slice::from_ref(&object));
        expect_method(classes.display, sel!(displayID), &number, &[]);
        expect_method(
            classes.mode,
            sel!(initWithWidth:height:refreshRate:),
            &object,
            &[u32::ENCODING, u32::ENCODING, f64::ENCODING],
        );

        let nothing = Encoding::Void;
        expect_method(classes.descriptor, sel!(setName:), &nothing, std::slice::from_ref(&object));
        expect_method(classes.descriptor, sel!(setMaxPixelsWide:), &nothing, std::slice::from_ref(&number));
        expect_method(classes.descriptor, sel!(setMaxPixelsHigh:), &nothing, std::slice::from_ref(&number));
        expect_method(classes.descriptor, sel!(setSizeInMillimeters:), &nothing, &[CGSize::ENCODING]);
        expect_method(classes.descriptor, sel!(setVendorID:), &nothing, std::slice::from_ref(&number));
        expect_method(classes.descriptor, sel!(setProductID:), &nothing, std::slice::from_ref(&number));
        expect_method(classes.descriptor, sel!(setSerialNum:), &nothing, std::slice::from_ref(&number));
        expect_method(classes.descriptor, sel!(setQueue:), &nothing, std::slice::from_ref(&object));
        expect_method(classes.settings, sel!(setHiDPI:), &nothing, std::slice::from_ref(&number));
        expect_method(classes.settings, sel!(setModes:), &nothing, std::slice::from_ref(&object));
    }

    #[test]
    fn a_class_is_an_nsobject_only_if_it_descends_from_it() {
        assert!(is_ns_object(NSObject::class()));
        assert!(is_ns_object(NSNumber::class()));
        // NSProxy is a root class of its own.
        let proxy = AnyClass::get(c"NSProxy").expect("NSProxy");
        assert!(!is_ns_object(proxy));
    }

    #[test]
    fn the_displays_of_this_mac_can_be_read() {
        let online = online_displays();
        eprintln!("online: {}", describe_all(&online));
        eprintln!("has a monitor of its own: {}", host_has_own_monitor(&online));
        eprintln!("graphics are headless: {}", graphics_are_headless());
        eprintln!("can make displays: {}", virtual_displays_available());
        assert_eq!(describe_all(&[]), "no display");
        for &id in &online {
            assert!(is_listed(id));
            let described = describe(id);
            assert!(described.starts_with(&format!("{id}[")) && described.ends_with(" Hz]"), "{described}");
            // None of them was made here.
            assert_ne!(CGDisplayVendorNumber(id), VENDOR_ID, "{described}");
            // The mode it is in is among the ones it offers, and is found the way the mode
            // wanted for a display made here is.
            let mode = current_mode(id).expect("a mode");
            let on_offer = modes_on_offer(id).expect("its modes");
            eprintln!("{id}: {} modes on offer", on_offer.len());
            let like_it = Shape {
                points_wide: mode.points_wide,
                points_high: mode.points_high,
                hi_dpi: mode.pixels_wide == mode.points_wide * 2,
                refresh_rate: mode.refresh_rate.round() as usize,
            };
            if like_it.pixels_wide() == mode.pixels_wide {
                assert!(mode.is(like_it));
                assert!(on_offer.iter().any(|offered| Mode::of(offered).is(like_it)), "{described}");
            }
        }
        if online.iter().any(|&id| CGDisplayIsBuiltin(id)) {
            assert!(host_has_own_monitor(&online));
        }
        // Nothing has been made, so nothing is left out.
        assert_eq!(HostDisplayManager::current_id(), 0);
        assert_eq!(other_displays(&HostDisplayManager::shared().state()), online);
    }
}
