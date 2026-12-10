//! Turning a viewer's keyboard and pointer events into events on this Mac.
//! (Port of `InputInjector` in `App/Sources/Host/InputInjector.swift`, and of
//! `App/Sources/Shared/InjectedInput.swift`.)

use std::collections::BTreeSet;
use std::sync::{Mutex, MutexGuard, PoisonError};

use objc2_core_foundation::{CFRetained, CFString, CGPoint};
use objc2_core_graphics::{
    CGDisplayBounds, CGEvent, CGEventField, CGEventFlags, CGEventSource, CGEventSourceStateID, CGEventTapLocation,
    CGEventType, CGKeyCode, CGMainDisplayID, CGMouseButton, CGPreflightPostEventAccess, CGScrollEventUnit,
};
use objc2_io_kit::{IOPMAssertionDeclareUserActivity, IOPMAssertionID, IOPMUserActiveType};
use remotemac_core::{Clock, InputEvent};

use crate::Rect;

/// Events posted here carry this in their source user data, so that a viewer running on the
/// same Mac can tell them from the user's own and not send them round again.
pub const INJECTED_MARKER: i64 = 0x524D_4143_494E_4A31; // "RMACINJ1"

/// Whether an event is one an [`InputInjector`] posted. A viewer on the same Mac as its host
/// (connected to itself) must never forward those again: otherwise one key press would echo
/// between the two roles forever.
pub fn is_injected(event: &CGEvent) -> bool {
    CGEvent::integer_value_field(Some(event), CGEventField::EventSourceUserData) == INJECTED_MARKER
}

/// The modifier keys (their virtual key codes), each with the flag that says it is held: left and
/// right Command, Shift, Option and Control, and Fn. In the order they are let go of.
const MODIFIER_KEYS: [(CGKeyCode, CGEventFlags); 9] = [
    (55, CGEventFlags::MaskCommand),
    (54, CGEventFlags::MaskCommand),
    (56, CGEventFlags::MaskShift),
    (60, CGEventFlags::MaskShift),
    (58, CGEventFlags::MaskAlternate),
    (61, CGEventFlags::MaskAlternate),
    (59, CGEventFlags::MaskControl),
    (62, CGEventFlags::MaskControl),
    (63, CGEventFlags::MaskSecondaryFn),
];

/// Remote input is declared to the system as user activity at most this often, in seconds.
const ACTIVITY_INTERVAL: f64 = 5.0;

/// Turns the viewer's input events into real HID-level events on this Mac.
/// Requires the Accessibility permission.
pub struct InputInjector {
    state: Mutex<State>,
}

struct State {
    source: Option<CFRetained<CGEventSource>>,
    bounds: Rect,
    buttons_down: BTreeSet<u8>,
    flags: CGEventFlags,
    last_point: CGPoint,
    scroll_remainder_x: f64,
    scroll_remainder_y: f64,
    last_activity_declared: f64,
    activity_assertion: IOPMAssertionID,
}

// SAFETY: the event source is a Core Foundation object, which may be retained, released and
// used from any thread as long as it is one at a time: it is only reached through the mutex
// around `State`. Everything else in `State` is plain data.
unsafe impl Send for State {}

impl InputInjector {
    pub fn new() -> Self {
        Self { state: Mutex::new(State::new()) }
    }

    /// Whether this process may post events (Accessibility).
    pub fn is_trusted() -> bool {
        CGPreflightPostEventAccess()
    }

    /// Where the display being shown is in the global display space: positions in events are
    /// fractions of it.
    pub fn set_display_bounds(&self, bounds: Rect) {
        self.lock().bounds = bounds;
    }

    /// Post one event. May be called from any thread, one call at a time.
    pub fn handle(&self, event: &InputEvent) {
        let mut state = self.lock();
        state.declare_activity();
        if let Some(made) = state.event_for(event) {
            post(&made);
        }
    }

    /// Let go of every key and button that is held (the viewer went away mid-press), so the
    /// host isn't left with a stuck Shift key or a drag in progress.
    pub fn release_all(&self) {
        self.lock().release(post);
    }

    /// Wake the display if it is asleep, as a key press would: a sleeping display captures as
    /// black. Remote input counts as user activity, which also keeps the display from idling off.
    pub fn wake_display(&self) {
        let mut state = self.lock();
        state.last_activity_declared = 0.0;
        state.declare_activity();
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Default for InputInjector {
    fn default() -> Self {
        Self::new()
    }
}

/// Events go in where the HID system's own do, so that everything downstream treats them as
/// coming from hardware.
fn post(event: &CGEvent) {
    CGEvent::post(CGEventTapLocation::HIDEventTap, Some(event));
}

impl State {
    fn new() -> Self {
        let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState);
        if let Some(source) = source.as_deref() {
            // Lets a viewer on this same Mac recognise our events.
            CGEventSource::set_user_data(Some(source), INJECTED_MARKER);
            // Don't let the events we post be throttled by the "local hardware was just used" filter.
            CGEventSource::set_local_events_suppression_interval(Some(source), 0.0);
        }
        let main = CGDisplayBounds(CGMainDisplayID());
        let bounds = Rect::new(main.origin.x, main.origin.y, main.size.width, main.size.height);
        Self {
            source,
            bounds,
            buttons_down: BTreeSet::new(),
            flags: CGEventFlags::empty(),
            last_point: CGPoint::new(bounds.x + bounds.width / 2.0, bounds.y + bounds.height / 2.0),
            scroll_remainder_x: 0.0,
            scroll_remainder_y: 0.0,
            last_activity_declared: 0.0,
            activity_assertion: 0,
        }
    }

    /// The event to post for what the viewer did, with what it changes about the buttons and
    /// modifiers that are held, the pointer's place and the scroll remainders noted. `None` when
    /// there is nothing to post: the system would not make the event, or there is no way to.
    fn event_for(&mut self, event: &InputEvent) -> Option<CFRetained<CGEvent>> {
        let source = self.source.as_deref();
        match *event {
            InputEvent::MouseMove { x, y, dx, dy } => {
                let p = point(self.bounds, x, y);
                let (kind, button) = move_kind(&self.buttons_down);
                let e = CGEvent::new_mouse_event(source, kind, p, button)?;
                CGEvent::set_integer_value_field(Some(&e), CGEventField::MouseEventDeltaX, dx.round() as i64);
                CGEvent::set_integer_value_field(Some(&e), CGEventField::MouseEventDeltaY, dy.round() as i64);
                CGEvent::set_flags(Some(&e), self.flags);
                self.last_point = p;
                Some(e)
            }

            InputEvent::MouseButton { button, down, x, y, click_count, modifiers } => {
                let p = point(self.bounds, x, y);
                self.flags = CGEventFlags(u64::from(modifiers));
                let (kind, cg_button) = button_kind(button, down);
                if down {
                    self.buttons_down.insert(button);
                } else {
                    self.buttons_down.remove(&button);
                }
                let e = CGEvent::new_mouse_event(source, kind, p, cg_button)?;
                CGEvent::set_integer_value_field(
                    Some(&e),
                    CGEventField::MouseEventClickState,
                    i64::from(click_count.max(1)),
                );
                if button > 1 {
                    CGEvent::set_integer_value_field(Some(&e), CGEventField::MouseEventButtonNumber, i64::from(button));
                }
                CGEvent::set_flags(Some(&e), self.flags);
                self.last_point = p;
                Some(e)
            }

            InputEvent::Scroll { dx, dy, phase, momentum_phase, continuous, x, y, modifiers } => {
                self.flags = CGEventFlags(u64::from(modifiers));
                let p = point(self.bounds, x, y);
                if continuous {
                    // Trackpad / Magic Mouse: pixel deltas with gesture + momentum phases, so the
                    // host app scrolls with the same inertia and rubber-banding as it would locally.
                    let (ix, remainder_x) = whole_pixels(dx, self.scroll_remainder_x);
                    let (iy, remainder_y) = whole_pixels(dy, self.scroll_remainder_y);
                    self.scroll_remainder_x = remainder_x;
                    self.scroll_remainder_y = remainder_y;
                    let e =
                        CGEvent::new_scroll_wheel_event2(source, CGScrollEventUnit::Pixel, 2, iy as i32, ix as i32, 0)?;
                    let e_ref = Some(&*e);
                    CGEvent::set_integer_value_field(e_ref, CGEventField::ScrollWheelEventIsContinuous, 1);
                    CGEvent::set_integer_value_field(e_ref, CGEventField::ScrollWheelEventPointDeltaAxis1, iy as i64);
                    CGEvent::set_integer_value_field(e_ref, CGEventField::ScrollWheelEventPointDeltaAxis2, ix as i64);
                    CGEvent::set_double_value_field(
                        e_ref,
                        CGEventField::ScrollWheelEventFixedPtDeltaAxis1,
                        f64::from(dy),
                    );
                    CGEvent::set_double_value_field(
                        e_ref,
                        CGEventField::ScrollWheelEventFixedPtDeltaAxis2,
                        f64::from(dx),
                    );
                    CGEvent::set_integer_value_field(
                        e_ref,
                        CGEventField::ScrollWheelEventScrollPhase,
                        i64::from(phase),
                    );
                    CGEvent::set_integer_value_field(
                        e_ref,
                        CGEventField::ScrollWheelEventMomentumPhase,
                        i64::from(momentum_phase),
                    );
                    CGEvent::set_location(e_ref, p);
                    CGEvent::set_flags(e_ref, self.flags);
                    if scroll_is_over(phase, momentum_phase) {
                        self.scroll_remainder_x = 0.0;
                        self.scroll_remainder_y = 0.0;
                    }
                    Some(e)
                } else {
                    // Classic wheel: deltas are in lines.
                    let e =
                        CGEvent::new_scroll_wheel_event2(source, CGScrollEventUnit::Line, 2, lines(dy), lines(dx), 0)?;
                    CGEvent::set_location(Some(&e), p);
                    CGEvent::set_flags(Some(&e), self.flags);
                    Some(e)
                }
            }

            InputEvent::Key { code, down, is_repeat, modifiers } => {
                self.flags = CGEventFlags(u64::from(modifiers));
                let e = CGEvent::new_keyboard_event(source, code, down)?;
                if is_repeat {
                    CGEvent::set_integer_value_field(Some(&e), CGEventField::KeyboardEventAutorepeat, 1);
                }
                CGEvent::set_flags(Some(&e), self.flags);
                Some(e)
            }

            InputEvent::FlagsChanged { code, modifiers } => {
                let new_flags = CGEventFlags(u64::from(modifiers));
                let down = modifier_is_down(code, new_flags);
                self.flags = new_flags;
                let e = CGEvent::new_keyboard_event(source, code, down)?;
                CGEvent::set_type(Some(&e), CGEventType::FlagsChanged);
                CGEvent::set_flags(Some(&e), self.flags);
                Some(e)
            }

            // No public way to synthesise trackpad gestures.
            InputEvent::Magnify { .. } => None,
        }
    }

    /// Make the events that let go of everything still held, handing each to `post` as it is
    /// made: every button that is down goes up where the pointer last was, then every modifier
    /// key that is down goes up.
    fn release(&mut self, mut post: impl FnMut(&CGEvent)) {
        let source = self.source.as_deref();
        for &button in &self.buttons_down {
            let (kind, cg_button) = button_kind(button, false);
            if let Some(e) = CGEvent::new_mouse_event(source, kind, self.last_point, cg_button) {
                post(&e);
            }
        }
        self.buttons_down.clear();
        for (code, mask) in MODIFIER_KEYS {
            if !self.flags.contains(mask) {
                continue;
            }
            if let Some(e) = CGEvent::new_keyboard_event(source, code, false) {
                CGEvent::set_type(Some(&e), CGEventType::FlagsChanged);
                CGEvent::set_flags(Some(&e), CGEventFlags::empty());
                post(&e);
            }
        }
        self.flags = CGEventFlags::empty();
    }

    /// Tell the system the user is active (which wakes a sleeping display and restarts its idle
    /// timer), unless that was done a moment ago.
    fn declare_activity(&mut self) {
        let now = Clock::now();
        if !activity_is_due(now, self.last_activity_declared) {
            return;
        }
        self.last_activity_declared = now;
        let name = CFString::from_static_str("RemoteMac remote input");
        // SAFETY: the name is a valid string, and `activity_assertion` is a valid place for the
        // assertion's id: the call reads it (to renew the assertion it made last time; 0 the
        // first time) and writes the id to use next time.
        unsafe {
            IOPMAssertionDeclareUserActivity(Some(&name), IOPMUserActiveType::Local, &mut self.activity_assertion);
        }
    }
}

/// Where a position given as fractions of the display (0…1, origin top-left) is in the global
/// display space. Positions outside the display are brought to its edge; the far edges are the
/// last point that is still on it.
fn point(bounds: Rect, x: f32, y: f32) -> CGPoint {
    let px = bounds.x + f64::from(fraction(x)) * bounds.width;
    let py = bounds.y + f64::from(fraction(y)) * bounds.height;
    CGPoint::new(px.min(bounds.x + bounds.width - 1.0), py.min(bounds.y + bounds.height - 1.0))
}

/// A position along the display, held to 0…1. (Not `clamp`, which hands back a position that is
/// not a number as it came: here that counts as 0, so that what is posted is always a place.)
#[allow(clippy::manual_clamp)]
fn fraction(v: f32) -> f32 {
    v.max(0.0).min(1.0)
}

/// What a pointer movement is while these buttons are held: a drag with the left button if it is
/// down, else with the right, else with another one that is; with none, a plain move.
fn move_kind(buttons_down: &BTreeSet<u8>) -> (CGEventType, CGMouseButton) {
    if buttons_down.contains(&0) {
        (CGEventType::LeftMouseDragged, CGMouseButton::Left)
    } else if buttons_down.contains(&1) {
        (CGEventType::RightMouseDragged, CGMouseButton::Right)
    } else if let Some(&other) = buttons_down.first() {
        (CGEventType::OtherMouseDragged, CGMouseButton(u32::from(other)))
    } else {
        (CGEventType::MouseMoved, CGMouseButton::Left)
    }
}

/// The event type and button for a button (0 left, 1 right, 2+ other) going down or up.
fn button_kind(button: u8, down: bool) -> (CGEventType, CGMouseButton) {
    match button {
        0 => (if down { CGEventType::LeftMouseDown } else { CGEventType::LeftMouseUp }, CGMouseButton::Left),
        1 => (if down { CGEventType::RightMouseDown } else { CGEventType::RightMouseUp }, CGMouseButton::Right),
        _ => (
            if down { CGEventType::OtherMouseDown } else { CGEventType::OtherMouseUp },
            CGMouseButton(u32::from(button)),
        ),
    }
}

/// How far to scroll now, in whole pixels, for a movement of `delta` pixels on top of what was
/// left over from the events before; and what is left over for the next.
fn whole_pixels(delta: f32, remainder: f64) -> (f64, f64) {
    let total = f64::from(delta) + remainder;
    let whole = total.trunc();
    (whole, total - whole)
}

/// Whether a scroll gesture has ended or been cancelled, or its momentum has run out: what is
/// left over then belongs to no later event.
fn scroll_is_over(phase: u8, momentum_phase: u8) -> bool {
    phase == 4 || phase == 8 || momentum_phase == 3
}

/// A wheel's movement in lines: any movement at all is at least one line.
fn lines(delta: f32) -> i32 {
    (if delta < 0.0 { delta.floor() } else { delta.ceil() }) as i32
}

/// Whether a modifier key is held, going by the flags that came with its change.
fn modifier_is_down(key_code: u16, flags: CGEventFlags) -> bool {
    match key_code {
        55 | 54 => flags.contains(CGEventFlags::MaskCommand),
        56 | 60 => flags.contains(CGEventFlags::MaskShift),
        58 | 61 => flags.contains(CGEventFlags::MaskAlternate),
        59 | 62 => flags.contains(CGEventFlags::MaskControl),
        63 => flags.contains(CGEventFlags::MaskSecondaryFn),
        57 => flags.contains(CGEventFlags::MaskAlphaShift),
        _ => false,
    }
}

/// Whether it is time to tell the system again that the user is active.
fn activity_is_due(now: f64, last_declared: f64) -> bool {
    now - last_declared > ACTIVITY_INTERVAL
}

// Nothing here posts an event or declares user activity: the events are made, looked at and
// thrown away.
#[cfg(test)]
mod tests {
    use super::*;

    const SHIFT: u32 = 0x2_0000;
    const CONTROL: u32 = 0x4_0000;
    const OPTION: u32 = 0x8_0000;
    const COMMAND: u32 = 0x10_0000;
    const FN: u32 = 0x80_0000;
    const CAPS_LOCK: u32 = 0x1_0000;

    fn state(bounds: Rect) -> State {
        let mut state = State::new();
        state.bounds = bounds;
        state
    }

    fn kind(e: &CGEvent) -> CGEventType {
        CGEvent::r#type(Some(e))
    }

    fn int(e: &CGEvent, field: CGEventField) -> i64 {
        CGEvent::integer_value_field(Some(e), field)
    }

    fn location(e: &CGEvent) -> (f64, f64) {
        let p = CGEvent::location(Some(e));
        (p.x, p.y)
    }

    /// The modifier flags of an event, without the bits that say which device they came from.
    fn modifiers(e: &CGEvent) -> u64 {
        CGEvent::flags(Some(e)).0 & 0xffff_0000
    }

    #[test]
    fn injector_can_be_shared_between_threads() {
        fn shared<T: Send + Sync>() {}
        shared::<InputInjector>();
    }

    #[test]
    fn positions_are_fractions_of_the_display() {
        let main = Rect::new(0.0, 0.0, 1920.0, 1080.0);
        assert_eq!(point(main, 0.0, 0.0), CGPoint::new(0.0, 0.0));
        assert_eq!(point(main, 0.5, 0.5), CGPoint::new(960.0, 540.0));
        assert_eq!(point(main, 0.25, 0.75), CGPoint::new(480.0, 810.0));
        // The far edges are the last point on the display, not the first point off it.
        assert_eq!(point(main, 1.0, 1.0), CGPoint::new(1919.0, 1079.0));
        // Outside the display: brought to its edge.
        assert_eq!(point(main, -0.5, 7.0), CGPoint::new(0.0, 1079.0));
        assert_eq!(point(main, f32::INFINITY, f32::NEG_INFINITY), CGPoint::new(1919.0, 0.0));
        assert_eq!(point(main, f32::NAN, f32::NAN), CGPoint::new(0.0, 0.0));

        // A second display to the left of and below the main one's top.
        let second = Rect::new(-1440.0, 200.0, 1440.0, 900.0);
        assert_eq!(point(second, 0.0, 0.0), CGPoint::new(-1440.0, 200.0));
        assert_eq!(point(second, 0.25, 0.75), CGPoint::new(-1080.0, 875.0));
        assert_eq!(point(second, 1.0, 1.0), CGPoint::new(-1.0, 1099.0));
        // Within a point of the far edge is still held to the last whole point.
        assert_eq!(point(second, 0.9995, 0.9995), CGPoint::new(-1.0, 1099.0));
        // Short of that, a position stays where it is.
        assert_eq!(point(second, 0.875, 0.875), CGPoint::new(-180.0, 987.5));
    }

    #[test]
    fn a_move_is_a_drag_of_the_button_that_is_held() {
        let held = |buttons: &[u8]| move_kind(&buttons.iter().copied().collect());
        assert_eq!(held(&[]), (CGEventType::MouseMoved, CGMouseButton::Left));
        assert_eq!(held(&[0]), (CGEventType::LeftMouseDragged, CGMouseButton::Left));
        assert_eq!(held(&[1]), (CGEventType::RightMouseDragged, CGMouseButton::Right));
        assert_eq!(held(&[2]), (CGEventType::OtherMouseDragged, CGMouseButton::Center));
        assert_eq!(held(&[4]), (CGEventType::OtherMouseDragged, CGMouseButton(4)));
        // The left button wins over the right, and either over any other.
        assert_eq!(held(&[1, 0, 3]), (CGEventType::LeftMouseDragged, CGMouseButton::Left));
        assert_eq!(held(&[3, 1]), (CGEventType::RightMouseDragged, CGMouseButton::Right));
    }

    #[test]
    fn buttons_map_to_event_types() {
        assert_eq!(button_kind(0, true), (CGEventType::LeftMouseDown, CGMouseButton::Left));
        assert_eq!(button_kind(0, false), (CGEventType::LeftMouseUp, CGMouseButton::Left));
        assert_eq!(button_kind(1, true), (CGEventType::RightMouseDown, CGMouseButton::Right));
        assert_eq!(button_kind(1, false), (CGEventType::RightMouseUp, CGMouseButton::Right));
        assert_eq!(button_kind(2, true), (CGEventType::OtherMouseDown, CGMouseButton::Center));
        assert_eq!(button_kind(2, false), (CGEventType::OtherMouseUp, CGMouseButton::Center));
        assert_eq!(button_kind(5, true), (CGEventType::OtherMouseDown, CGMouseButton(5)));
        assert_eq!(button_kind(255, false), (CGEventType::OtherMouseUp, CGMouseButton(255)));
    }

    #[test]
    fn scrolling_carries_fractions_of_a_pixel() {
        // Three movements of 0.4 px: nothing, nothing, then one pixel.
        let (whole, remainder) = whole_pixels(0.4, 0.0);
        assert_eq!(whole, 0.0);
        let (whole, remainder) = whole_pixels(0.4, remainder);
        assert_eq!(whole, 0.0);
        let (whole, remainder) = whole_pixels(0.4, remainder);
        assert_eq!(whole, 1.0);
        assert!((remainder - 0.2).abs() < 1e-6, "{remainder}");

        // The other way: rounding is toward zero, so the remainder keeps its sign.
        let (whole, remainder) = whole_pixels(-0.6, 0.0);
        assert_eq!(whole, 0.0);
        assert!((remainder - -0.6).abs() < 1e-6);
        let (whole, remainder) = whole_pixels(-0.6, remainder);
        assert_eq!(whole, -1.0);
        assert!((remainder - -0.2).abs() < 1e-6);

        // A turn-round uses up what was left over.
        let (whole, remainder) = whole_pixels(1.5, -0.75);
        assert_eq!((whole, remainder), (0.0, 0.75));
        assert_eq!(whole_pixels(12.0, 0.0), (12.0, 0.0));
        assert_eq!(whole_pixels(-7.25, 0.0), (-7.0, -0.25));

        // What is sent adds up to what was scrolled.
        let mut remainder = 0.0;
        let mut sent = 0.0;
        for _ in 0..1000 {
            let (whole, left) = whole_pixels(0.3125, remainder);
            sent += whole;
            remainder = left;
        }
        assert_eq!((sent, remainder), (312.0, 0.5));
    }

    #[test]
    fn a_scroll_ends_with_its_gesture_or_its_momentum() {
        assert!(scroll_is_over(4, 0)); // ended
        assert!(scroll_is_over(8, 0)); // cancelled
        assert!(scroll_is_over(0, 3)); // momentum ended
        assert!(!scroll_is_over(1, 0)); // began
        assert!(!scroll_is_over(2, 0)); // changed
        assert!(!scroll_is_over(128, 0)); // may begin
        assert!(!scroll_is_over(0, 1)); // momentum began
        assert!(!scroll_is_over(0, 2)); // momentum continues
        assert!(!scroll_is_over(0, 0)); // a mouse with a smooth wheel: no phases at all
    }

    #[test]
    fn a_wheel_moves_by_at_least_a_line() {
        assert_eq!(lines(0.0), 0);
        assert_eq!(lines(-0.0), 0);
        assert_eq!(lines(0.1), 1);
        assert_eq!(lines(-0.1), -1);
        assert_eq!(lines(1.0), 1);
        assert_eq!(lines(-1.0), -1);
        assert_eq!(lines(2.5), 3);
        assert_eq!(lines(-2.5), -3);
        assert_eq!(lines(f32::NAN), 0);
    }

    #[test]
    fn modifier_keys_are_down_when_their_flag_is_set() {
        let down = |code: u16, modifiers: u32| modifier_is_down(code, CGEventFlags(u64::from(modifiers)));
        for (codes, flag) in [
            ([55u16, 54], COMMAND),
            ([56, 60], SHIFT),
            ([58, 61], OPTION),
            ([59, 62], CONTROL),
            ([63, 63], FN),
            ([57, 57], CAPS_LOCK),
        ] {
            for code in codes {
                assert!(down(code, flag), "{code}");
                assert!(down(code, flag | 0x100), "{code}");
                assert!(!down(code, 0), "{code}");
                assert!(!down(code, !flag), "{code}");
            }
        }
        // Not a modifier key.
        assert!(!down(0, u32::MAX));
        assert!(!down(49, u32::MAX));
    }

    #[test]
    fn activity_is_declared_every_five_seconds_at_most() {
        assert!(activity_is_due(1000.0, 0.0));
        assert!(!activity_is_due(1000.0, 999.0));
        assert!(!activity_is_due(1000.0, 995.0));
        assert!(activity_is_due(1000.0, 994.9));
    }

    #[test]
    fn events_carry_the_marker() {
        let mut state = state(Rect::new(0.0, 0.0, 1000.0, 500.0));
        assert!(state.source.is_some(), "no event source: is there a window server?");
        for event in [
            InputEvent::MouseMove { x: 0.5, y: 0.5, dx: 0.0, dy: 0.0 },
            InputEvent::MouseButton { button: 0, down: true, x: 0.5, y: 0.5, click_count: 1, modifiers: 0 },
            InputEvent::MouseButton { button: 0, down: false, x: 0.5, y: 0.5, click_count: 1, modifiers: 0 },
            InputEvent::Scroll {
                dx: 0.0,
                dy: 3.0,
                phase: 2,
                momentum_phase: 0,
                continuous: true,
                x: 0.5,
                y: 0.5,
                modifiers: 0,
            },
            InputEvent::Scroll {
                dx: 0.0,
                dy: 1.0,
                phase: 0,
                momentum_phase: 0,
                continuous: false,
                x: 0.5,
                y: 0.5,
                modifiers: 0,
            },
            InputEvent::Key { code: 80, down: true, is_repeat: false, modifiers: 0 },
            InputEvent::FlagsChanged { code: 56, modifiers: SHIFT },
        ] {
            let e = state.event_for(&event).expect("an event");
            assert!(is_injected(&e), "{event:?}");
        }

        // An event from anywhere else does not.
        let other = CGEvent::new_keyboard_event(None, 80, true).expect("an event");
        assert!(!is_injected(&other));
        let private = CGEventSource::new(CGEventSourceStateID::Private);
        let other = CGEvent::new_mouse_event(
            private.as_deref(),
            CGEventType::MouseMoved,
            CGPoint::new(1.0, 1.0),
            CGMouseButton::Left,
        )
        .expect("an event");
        assert!(!is_injected(&other));
    }

    #[test]
    fn the_pointer_moves_and_drags() {
        // Until it is told otherwise, the display is the main one, and the pointer in its middle.
        let mut state = State::new();
        let main = CGDisplayBounds(CGMainDisplayID());
        assert_eq!(state.bounds, Rect::new(main.origin.x, main.origin.y, main.size.width, main.size.height));
        assert_eq!(
            (state.last_point.x, state.last_point.y),
            (main.origin.x + main.size.width / 2.0, main.origin.y + main.size.height / 2.0)
        );
        state.bounds = Rect::new(100.0, 50.0, 1000.0, 500.0);

        let e = state.event_for(&InputEvent::MouseMove { x: 0.25, y: 0.5, dx: 2.5, dy: -3.4 }).unwrap();
        assert_eq!(kind(&e), CGEventType::MouseMoved);
        assert_eq!(location(&e), (350.0, 300.0));
        assert_eq!(int(&e, CGEventField::MouseEventDeltaX), 3); // halves round away from zero
        assert_eq!(int(&e, CGEventField::MouseEventDeltaY), -3);
        assert_eq!(modifiers(&e), 0);
        assert_eq!((state.last_point.x, state.last_point.y), (350.0, 300.0));

        // A double click with Shift held: the second press says so, and the flags stay for the moves after.
        let e = state
            .event_for(&InputEvent::MouseButton {
                button: 0,
                down: true,
                x: 0.5,
                y: 0.5,
                click_count: 2,
                modifiers: SHIFT,
            })
            .unwrap();
        assert_eq!(kind(&e), CGEventType::LeftMouseDown);
        assert_eq!(location(&e), (600.0, 300.0));
        assert_eq!(int(&e, CGEventField::MouseEventClickState), 2);
        assert_eq!(int(&e, CGEventField::MouseEventButtonNumber), 0);
        assert_eq!(modifiers(&e), u64::from(SHIFT));
        assert!(state.buttons_down.contains(&0));

        let e = state.event_for(&InputEvent::MouseMove { x: 1.0, y: 1.0, dx: -0.5, dy: 0.4 }).unwrap();
        assert_eq!(kind(&e), CGEventType::LeftMouseDragged);
        assert_eq!(location(&e), (1099.0, 549.0));
        assert_eq!(int(&e, CGEventField::MouseEventDeltaX), -1);
        assert_eq!(int(&e, CGEventField::MouseEventDeltaY), 0);
        assert_eq!(modifiers(&e), u64::from(SHIFT));

        // A click count of 0 is a single click.
        let e = state
            .event_for(&InputEvent::MouseButton {
                button: 0,
                down: false,
                x: 1.0,
                y: 1.0,
                click_count: 0,
                modifiers: 0,
            })
            .unwrap();
        assert_eq!(kind(&e), CGEventType::LeftMouseUp);
        assert_eq!(int(&e, CGEventField::MouseEventClickState), 1);
        assert_eq!(modifiers(&e), 0);
        assert!(state.buttons_down.is_empty());
        assert_eq!((state.last_point.x, state.last_point.y), (1099.0, 549.0));

        // The right button.
        let e = state
            .event_for(&InputEvent::MouseButton { button: 1, down: true, x: 0.0, y: 0.0, click_count: 1, modifiers: 0 })
            .unwrap();
        assert_eq!(kind(&e), CGEventType::RightMouseDown);
        assert_eq!(int(&e, CGEventField::MouseEventButtonNumber), 1);
        let e = state.event_for(&InputEvent::MouseMove { x: 0.0, y: 0.0, dx: 0.0, dy: 0.0 }).unwrap();
        assert_eq!(kind(&e), CGEventType::RightMouseDragged);
        let e = state
            .event_for(&InputEvent::MouseButton {
                button: 1,
                down: false,
                x: 0.0,
                y: 0.0,
                click_count: 1,
                modifiers: 0,
            })
            .unwrap();
        assert_eq!(kind(&e), CGEventType::RightMouseUp);

        // Another button says which one it is.
        let e = state
            .event_for(&InputEvent::MouseButton { button: 4, down: true, x: 0.0, y: 0.0, click_count: 1, modifiers: 0 })
            .unwrap();
        assert_eq!(kind(&e), CGEventType::OtherMouseDown);
        assert_eq!(int(&e, CGEventField::MouseEventButtonNumber), 4);
        assert_eq!(location(&e), (100.0, 50.0));
        let e = state.event_for(&InputEvent::MouseMove { x: 0.0, y: 0.0, dx: 0.0, dy: 0.0 }).unwrap();
        assert_eq!(kind(&e), CGEventType::OtherMouseDragged);
        assert_eq!(int(&e, CGEventField::MouseEventButtonNumber), 4);
        let e = state
            .event_for(&InputEvent::MouseButton {
                button: 4,
                down: false,
                x: 0.0,
                y: 0.0,
                click_count: 1,
                modifiers: 0,
            })
            .unwrap();
        assert_eq!(kind(&e), CGEventType::OtherMouseUp);
        assert_eq!(int(&e, CGEventField::MouseEventButtonNumber), 4);
        assert!(state.buttons_down.is_empty());
    }

    #[test]
    fn a_trackpad_scrolls_by_pixels_with_its_phases() {
        let mut state = state(Rect::new(0.0, 0.0, 1000.0, 500.0));
        let scroll = |dx: f32, dy: f32, phase: u8, momentum_phase: u8| InputEvent::Scroll {
            dx,
            dy,
            phase,
            momentum_phase,
            continuous: true,
            x: 0.5,
            y: 0.5,
            modifiers: OPTION,
        };

        let e = state.event_for(&scroll(1.5, -2.75, 1, 0)).unwrap();
        assert_eq!(kind(&e), CGEventType::ScrollWheel);
        assert_eq!(int(&e, CGEventField::ScrollWheelEventIsContinuous), 1);
        assert_eq!(int(&e, CGEventField::ScrollWheelEventPointDeltaAxis1), -2);
        assert_eq!(int(&e, CGEventField::ScrollWheelEventPointDeltaAxis2), 1);
        let fixed = |e: &CGEvent, field| CGEvent::double_value_field(Some(e), field);
        assert!((fixed(&e, CGEventField::ScrollWheelEventFixedPtDeltaAxis1) - -2.75).abs() < 1e-3);
        assert!((fixed(&e, CGEventField::ScrollWheelEventFixedPtDeltaAxis2) - 1.5).abs() < 1e-3);
        assert_eq!(int(&e, CGEventField::ScrollWheelEventScrollPhase), 1);
        assert_eq!(int(&e, CGEventField::ScrollWheelEventMomentumPhase), 0);
        assert_eq!(location(&e), (500.0, 250.0));
        assert_eq!(modifiers(&e), u64::from(OPTION));
        assert_eq!((state.scroll_remainder_x, state.scroll_remainder_y), (0.5, -0.75));

        // What was left over goes into the next event.
        let e = state.event_for(&scroll(0.5, -0.25, 2, 0)).unwrap();
        assert_eq!(int(&e, CGEventField::ScrollWheelEventPointDeltaAxis1), -1);
        assert_eq!(int(&e, CGEventField::ScrollWheelEventPointDeltaAxis2), 1);
        assert_eq!(int(&e, CGEventField::ScrollWheelEventScrollPhase), 2);
        assert_eq!((state.scroll_remainder_x, state.scroll_remainder_y), (0.0, 0.0));

        // The end of the gesture throws away what is left over...
        let e = state.event_for(&scroll(0.25, 0.25, 4, 0)).unwrap();
        assert_eq!(int(&e, CGEventField::ScrollWheelEventPointDeltaAxis1), 0);
        assert_eq!(int(&e, CGEventField::ScrollWheelEventScrollPhase), 4);
        assert_eq!((state.scroll_remainder_x, state.scroll_remainder_y), (0.0, 0.0));

        // ...the momentum after it carries its own, until it ends too.
        let e = state.event_for(&scroll(0.0, 0.75, 0, 1)).unwrap();
        assert_eq!(int(&e, CGEventField::ScrollWheelEventScrollPhase), 0);
        assert_eq!(int(&e, CGEventField::ScrollWheelEventMomentumPhase), 1);
        assert_eq!(state.scroll_remainder_y, 0.75);
        let e = state.event_for(&scroll(0.0, 0.75, 0, 2)).unwrap();
        assert_eq!(int(&e, CGEventField::ScrollWheelEventPointDeltaAxis1), 1);
        assert_eq!(int(&e, CGEventField::ScrollWheelEventMomentumPhase), 2);
        assert_eq!(state.scroll_remainder_y, 0.5);
        let e = state.event_for(&scroll(0.0, 0.25, 0, 3)).unwrap();
        assert_eq!(int(&e, CGEventField::ScrollWheelEventMomentumPhase), 3);
        assert_eq!((state.scroll_remainder_x, state.scroll_remainder_y), (0.0, 0.0));

        // A cancelled gesture too.
        state.event_for(&scroll(0.5, 0.5, 2, 0)).unwrap();
        assert_eq!((state.scroll_remainder_x, state.scroll_remainder_y), (0.5, 0.5));
        state.event_for(&scroll(0.0, 0.0, 8, 0)).unwrap();
        assert_eq!((state.scroll_remainder_x, state.scroll_remainder_y), (0.0, 0.0));
    }

    #[test]
    fn a_wheel_scrolls_by_lines() {
        let mut state = state(Rect::new(0.0, 0.0, 1000.0, 500.0));
        state.scroll_remainder_y = 0.5;
        let e = state
            .event_for(&InputEvent::Scroll {
                dx: -0.1,
                dy: 2.5,
                phase: 0,
                momentum_phase: 0,
                continuous: false,
                x: 0.125,
                y: 0.875,
                modifiers: COMMAND,
            })
            .unwrap();
        assert_eq!(kind(&e), CGEventType::ScrollWheel);
        assert_eq!(int(&e, CGEventField::ScrollWheelEventIsContinuous), 0);
        assert_eq!(int(&e, CGEventField::ScrollWheelEventDeltaAxis1), 3);
        assert_eq!(int(&e, CGEventField::ScrollWheelEventDeltaAxis2), -1);
        assert_eq!(location(&e), (125.0, 437.5));
        assert_eq!(modifiers(&e), u64::from(COMMAND));
        // A wheel leaves a trackpad's remainders alone.
        assert_eq!(state.scroll_remainder_y, 0.5);
    }

    #[test]
    fn keys_go_down_repeat_and_come_up() {
        let mut state = state(Rect::new(0.0, 0.0, 1000.0, 500.0));

        let e =
            state.event_for(&InputEvent::Key { code: 0, down: true, is_repeat: false, modifiers: COMMAND }).unwrap();
        assert_eq!(kind(&e), CGEventType::KeyDown);
        assert_eq!(int(&e, CGEventField::KeyboardEventKeycode), 0);
        assert_eq!(int(&e, CGEventField::KeyboardEventAutorepeat), 0);
        assert_eq!(modifiers(&e), u64::from(COMMAND));

        let e = state.event_for(&InputEvent::Key { code: 0, down: true, is_repeat: true, modifiers: COMMAND }).unwrap();
        assert_eq!(kind(&e), CGEventType::KeyDown);
        assert_eq!(int(&e, CGEventField::KeyboardEventAutorepeat), 1);

        let e = state.event_for(&InputEvent::Key { code: 0, down: false, is_repeat: false, modifiers: 0 }).unwrap();
        assert_eq!(kind(&e), CGEventType::KeyUp);
        assert_eq!(int(&e, CGEventField::KeyboardEventKeycode), 0);
        assert_eq!(modifiers(&e), 0);
        assert_eq!(state.flags, CGEventFlags::empty());

        // The flags a key came with stay for the pointer events after it.
        state.event_for(&InputEvent::Key { code: 126, down: true, is_repeat: false, modifiers: SHIFT | FN }).unwrap();
        let e = state.event_for(&InputEvent::MouseMove { x: 0.0, y: 0.0, dx: 0.0, dy: 0.0 }).unwrap();
        assert_eq!(modifiers(&e), u64::from(SHIFT | FN));
    }

    #[test]
    fn modifier_keys_change_the_flags() {
        let mut state = state(Rect::new(0.0, 0.0, 1000.0, 500.0));

        let e = state.event_for(&InputEvent::FlagsChanged { code: 56, modifiers: SHIFT }).unwrap();
        assert_eq!(kind(&e), CGEventType::FlagsChanged);
        assert_eq!(int(&e, CGEventField::KeyboardEventKeycode), 56);
        assert_eq!(modifiers(&e), u64::from(SHIFT));
        assert_eq!(state.flags, CGEventFlags::MaskShift);

        let e = state.event_for(&InputEvent::FlagsChanged { code: 55, modifiers: SHIFT | COMMAND }).unwrap();
        assert_eq!(kind(&e), CGEventType::FlagsChanged);
        assert_eq!(int(&e, CGEventField::KeyboardEventKeycode), 55);
        assert_eq!(modifiers(&e), u64::from(SHIFT | COMMAND));

        let e = state.event_for(&InputEvent::FlagsChanged { code: 56, modifiers: COMMAND }).unwrap();
        assert_eq!(kind(&e), CGEventType::FlagsChanged);
        assert_eq!(int(&e, CGEventField::KeyboardEventKeycode), 56);
        assert_eq!(modifiers(&e), u64::from(COMMAND));
        assert_eq!(state.flags, CGEventFlags::MaskCommand);
    }

    #[test]
    fn a_pinch_posts_nothing() {
        let mut state = state(Rect::new(0.0, 0.0, 1000.0, 500.0));
        assert!(state.event_for(&InputEvent::Magnify { delta: 0.1, phase: 2 }).is_none());
    }

    #[test]
    fn everything_held_is_let_go() {
        let mut state = state(Rect::new(0.0, 0.0, 1000.0, 500.0));
        let mut released = Vec::new();

        // Nothing held: nothing to do.
        state.release(|e| released.push(CGEvent::new_copy(Some(e)).unwrap()));
        assert!(released.is_empty());

        for button in [3, 0, 1] {
            state.event_for(&InputEvent::MouseButton {
                button,
                down: true,
                x: 0.125,
                y: 0.25,
                click_count: 1,
                modifiers: SHIFT | COMMAND | CAPS_LOCK,
            });
        }
        state.event_for(&InputEvent::MouseMove { x: 0.25, y: 0.75, dx: 0.0, dy: 0.0 });

        state.release(|e| released.push(CGEvent::new_copy(Some(e)).unwrap()));
        assert!(state.buttons_down.is_empty());
        assert_eq!(state.flags, CGEventFlags::empty());

        // The buttons go up where the pointer was last...
        let buttons: Vec<_> = released[..3]
            .iter()
            .map(|e| (kind(e), int(e, CGEventField::MouseEventButtonNumber), location(e)))
            .collect();
        assert_eq!(
            buttons,
            [
                (CGEventType::LeftMouseUp, 0, (250.0, 375.0)),
                (CGEventType::RightMouseUp, 1, (250.0, 375.0)),
                (CGEventType::OtherMouseUp, 3, (250.0, 375.0)),
            ]
        );
        // ...then both Command keys and both Shift keys, with no flags left. (Caps Lock is a
        // state, not a key that is held.)
        let keys: Vec<_> =
            released[3..].iter().map(|e| (kind(e), int(e, CGEventField::KeyboardEventKeycode), modifiers(e))).collect();
        assert_eq!(
            keys,
            [
                (CGEventType::FlagsChanged, 55, 0),
                (CGEventType::FlagsChanged, 54, 0),
                (CGEventType::FlagsChanged, 56, 0),
                (CGEventType::FlagsChanged, 60, 0),
            ]
        );
        assert!(released.iter().all(|e| is_injected(e)));

        // A second time there is nothing left.
        released.clear();
        state.release(|e| released.push(CGEvent::new_copy(Some(e)).unwrap()));
        assert!(released.is_empty());
    }
}
