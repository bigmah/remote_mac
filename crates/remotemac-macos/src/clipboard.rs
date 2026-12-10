//! Keeping two Macs' clipboards the same (text only).
//! (Port of `App/Sources/Shared/ClipboardSync.swift`.)

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr::NonNull;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use block2::RcBlock;
use objc2::rc::{Retained, autoreleasepool};
use objc2_app_kit::{NSPasteboard, NSPasteboardTypeString};
use objc2_foundation::{NSRunLoop, NSRunLoopCommonModes, NSString, NSTimer};

use crate::util::on_main;

/// How often the clipboard is looked at, in seconds.
const POLL_INTERVAL: f64 = 0.4;

/// Text of this many bytes of UTF-8 or more is not sent.
const TEXT_LIMIT: usize = 1_000_000;

/// Plain-text clipboard sync between the two Macs.
pub struct ClipboardSync {
    state: Arc<Mutex<State>>,
}

struct State {
    timer: Option<Retained<NSTimer>>,
    change_count: isize,
    last_applied: Option<String>,
    last_sent: Option<String>,
    /// A pasteboard of this name in place of the Mac's clipboard.
    name: Option<String>,
}

// SAFETY: the timer is only made, scheduled and invalidated on the main thread, where `start`
// and `stop` do their work; other threads do no more than hold the state it is kept in (and
// retain counts are atomic). The rest is plain data.
unsafe impl Send for State {}

impl ClipboardSync {
    /// Keeping this Mac's clipboard and the other's the same.
    pub fn new() -> Self {
        Self::on(None)
    }

    /// The same for a pasteboard of this name, in place of the clipboard: for trying it out
    /// without touching what the person at this Mac has copied. (Whoever names one sees to
    /// its end: `-[NSPasteboard releaseGlobally]`.)
    pub fn on(name: Option<&str>) -> Self {
        let change_count = autoreleasepool(|_| board(name).changeCount());
        Self { state: Arc::new(Mutex::new(State { timer: None, change_count, last_applied: None, last_sent: None, name: name.map(String::from) })) }
    }

    /// From here on, the pasteboard of this name (or, with none, the clipboard). What was on
    /// the one before is forgotten; what is on this one already is not taken for a new copy.
    pub fn keep(&self, name: Option<&str>) {
        let change_count = autoreleasepool(|_| board(name).changeCount());
        let mut state = lock(&self.state);
        if state.name.as_deref() != name {
            state.name = name.map(String::from);
            state.change_count = change_count;
            state.last_applied = None;
            state.last_sent = None;
        }
    }

    /// Start watching the clipboard. `on_local_copy` is called (on the main thread) with text
    /// copied on this Mac — not with what [`apply`](Self::apply) put there. May be called from
    /// any thread.
    pub fn start(&self, on_local_copy: impl Fn(String) + Send + 'static) {
        let state = Arc::clone(&self.state);
        on_main(move || {
            stop_timer(&state);
            let name = lock(&state).name.clone();
            lock(&state).change_count = board(name.as_deref()).changeCount();
            // The timer does not keep the state alive: once the `ClipboardSync` is gone it has
            // nothing to do.
            let weak = Arc::downgrade(&state);
            let block = RcBlock::new(move |_: NonNull<NSTimer>| {
                let Some(state) = weak.upgrade() else { return };
                // The run loop called: a panic must not unwind into it.
                let outcome = catch_unwind(AssertUnwindSafe(|| {
                    let name = lock(&state).name.clone();
                    if let Some(text) = copied_text(&board(name.as_deref()), &state) {
                        on_local_copy(text);
                    }
                }));
                if outcome.is_err() {
                    remotemac_core::error!("clipboard: looking at what was copied panicked");
                }
            });
            // SAFETY: the block is sendable (everything it holds is `Send`), though it is only
            // ever called by the main run loop.
            let timer = unsafe { NSTimer::timerWithTimeInterval_repeats_block(POLL_INTERVAL, true, &block) };
            // SAFETY: a valid timer that is in no run loop yet, and one of the system's own modes.
            unsafe { NSRunLoop::mainRunLoop().addTimer_forMode(&timer, NSRunLoopCommonModes) };
            lock(&state).timer = Some(timer);
        });
    }

    /// Stop watching. May be called from any thread.
    pub fn stop(&self) {
        let state = Arc::clone(&self.state);
        on_main(move || stop_timer(&state));
    }

    /// Put text copied on the other Mac on this one's clipboard. May be called from any thread.
    pub fn apply(&self, text: &str) {
        let state = Arc::clone(&self.state);
        let text = text.to_owned();
        on_main(move || {
            let name = lock(&state).name.clone();
            put(&board(name.as_deref()), &state, text);
        });
    }
}

impl Default for ClipboardSync {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for ClipboardSync {
    fn drop(&mut self) {
        // A timer nobody can stop any more would go on firing for nothing.
        self.stop();
    }
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Main thread.
fn stop_timer(state: &Mutex<State>) {
    let timer = lock(state).timer.take();
    if let Some(timer) = timer {
        timer.invalidate();
    }
}

/// The Mac's clipboard, or the pasteboard of this name.
fn board(name: Option<&str>) -> Retained<NSPasteboard> {
    match name {
        Some(name) => NSPasteboard::pasteboardWithName(&NSString::from_str(name)),
        None => NSPasteboard::generalPasteboard(),
    }
}

fn text_on(pasteboard: &NSPasteboard) -> Option<String> {
    // SAFETY: a constant of AppKit's, there for as long as the process is.
    let text = pasteboard.stringForType(unsafe { NSPasteboardTypeString })?;
    Some(text.to_string())
}

/// What the timer looks for: text that was copied on this Mac since the last look and that the
/// other Mac should have.
fn copied_text(pasteboard: &NSPasteboard, state: &Mutex<State>) -> Option<String> {
    {
        let mut state = lock(state);
        if pasteboard.changeCount() == state.change_count {
            return None;
        }
        state.change_count = pasteboard.changeCount();
    }
    let text = text_on(pasteboard)?;
    let mut state = lock(state);
    // Skip what the other side just gave us (and what we already sent) so the two ends never ping-pong.
    // (Text too long to send is ruled out first: comparing it would be work for nothing.)
    if text.len() >= TEXT_LIMIT
        || state.last_applied.as_deref().is_some_and(|applied| same_text(&text, applied))
        || state.last_sent.as_deref().is_some_and(|sent| same_text(&text, sent))
    {
        return None;
    }
    state.last_sent = Some(text.clone());
    Some(text)
}

/// Put text that was copied on the other Mac on a pasteboard, unless it is there already.
fn put(pasteboard: &NSPasteboard, state: &Mutex<State>, text: String) {
    if text_on(pasteboard).is_some_and(|current| same_text(&text, &current)) {
        return;
    }
    let ns_text = NSString::from_str(&text);
    lock(state).last_applied = Some(text);
    pasteboard.clearContents();
    // SAFETY: a constant of AppKit's, there for as long as the process is.
    pasteboard.setString_forType(&ns_text, unsafe { NSPasteboardTypeString });
    lock(state).change_count = pasteboard.changeCount();
}

/// Whether two pieces of text are the same to whoever reads them, which is how the Swift app
/// compares strings: text that differs only in how its accented letters are put together (one
/// character, or a letter and a combining mark) is the same text.
fn same_text(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    // Plain ASCII has only the one way of being written.
    if a.is_ascii() && b.is_ascii() {
        return false;
    }
    let a = NSString::from_str(a).decomposedStringWithCanonicalMapping();
    let b = NSString::from_str(b).decomposedStringWithCanonicalMapping();
    a.isEqualToString(&b)
}

// These never touch the clipboard: a pasteboard of their own stands in for it.
#[cfg(test)]
mod tests {
    use super::*;

    struct Scratch {
        pasteboard: Retained<NSPasteboard>,
        state: Mutex<State>,
    }

    impl Scratch {
        fn new() -> Self {
            let pasteboard = NSPasteboard::pasteboardWithUniqueName();
            let state = Mutex::new(State {
                timer: None,
                change_count: pasteboard.changeCount(),
                last_applied: None,
                last_sent: None,
                name: None,
            });
            Self { pasteboard, state }
        }

        /// What copying text on this Mac does.
        fn copy(&self, text: &str) {
            self.pasteboard.clearContents();
            // SAFETY: a constant of AppKit's.
            assert!(self.pasteboard.setString_forType(&NSString::from_str(text), unsafe { NSPasteboardTypeString }));
        }

        fn poll(&self) -> Option<String> {
            copied_text(&self.pasteboard, &self.state)
        }

        fn apply(&self, text: &str) {
            put(&self.pasteboard, &self.state, text.to_owned());
        }

        fn text(&self) -> Option<String> {
            text_on(&self.pasteboard)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            // SAFETY: `-[NSPasteboard releaseGlobally]` takes nothing and returns nothing; it
            // frees what the pasteboard server keeps for a pasteboard made with a unique name.
            let _: () = unsafe { objc2::msg_send![&*self.pasteboard, releaseGlobally] };
        }
    }

    #[test]
    fn a_named_pasteboard_stands_in_for_the_clipboard() {
        let name = format!("rm-test-clipboard-{}", std::process::id());
        let named = board(Some(&name));
        named.clearContents();
        // SAFETY: a constant of AppKit's.
        assert!(named.setString_forType(&NSString::from_str("there before"), unsafe { NSPasteboardTypeString }));
        let general = NSPasteboard::generalPasteboard().changeCount();

        let sync = ClipboardSync::on(Some(&name));
        // What was there when it began is not a copy to send.
        assert_eq!(copied_text(&board(Some(&name)), &sync.state), None);
        named.clearContents();
        // SAFETY: as above.
        assert!(named.setString_forType(&NSString::from_str("copied here"), unsafe { NSPasteboardTypeString }));
        assert_eq!(copied_text(&board(Some(&name)), &sync.state).as_deref(), Some("copied here"));
        // What the other Mac copied goes on it, and is not sent back.
        put(&board(Some(&name)), &sync.state, "copied there".to_owned());
        assert_eq!(text_on(&named).as_deref(), Some("copied there"));
        assert_eq!(copied_text(&board(Some(&name)), &sync.state), None);

        // Told to keep the same one, nothing is forgotten; told another, everything is.
        sync.keep(Some(&name));
        assert_eq!(lock(&sync.state).last_applied.as_deref(), Some("copied there"));
        let other = format!("{name}-other");
        sync.keep(Some(&other));
        assert_eq!(lock(&sync.state).name.as_deref(), Some(other.as_str()));
        assert_eq!(lock(&sync.state).last_applied, None);

        // None of it touched the Mac's own clipboard. (Someone copying at this very moment
        // would: the count is all that is looked at.)
        assert_eq!(NSPasteboard::generalPasteboard().changeCount(), general);
        for pasteboard in [named, board(Some(&other))] {
            // SAFETY: `-[NSPasteboard releaseGlobally]` takes nothing and returns nothing.
            let _: () = unsafe { objc2::msg_send![&*pasteboard, releaseGlobally] };
        }
    }

    #[test]
    fn sync_can_be_shared_between_threads() {
        fn shared<T: Send + Sync>() {}
        shared::<ClipboardSync>();
    }

    #[test]
    fn a_local_copy_is_reported_once() {
        let scratch = Scratch::new();
        assert_eq!(scratch.poll(), None);

        scratch.copy("hello");
        assert_eq!(scratch.poll().as_deref(), Some("hello"));
        assert_eq!(scratch.poll(), None);

        scratch.copy("world");
        assert_eq!(scratch.poll().as_deref(), Some("world"));

        // Copying the same again changes the clipboard's count but is nothing new.
        scratch.copy("world");
        assert_eq!(scratch.poll(), None);
        assert_eq!(lock(&scratch.state).change_count, scratch.pasteboard.changeCount());

        scratch.copy("hello");
        assert_eq!(scratch.poll().as_deref(), Some("hello"));
    }

    #[test]
    fn what_the_other_mac_copied_is_not_sent_back() {
        let scratch = Scratch::new();
        scratch.apply("from the other Mac");
        assert_eq!(scratch.text().as_deref(), Some("from the other Mac"));
        assert_eq!(scratch.poll(), None);

        // Not even when something puts the same text there again.
        scratch.copy("from the other Mac");
        assert_eq!(scratch.poll(), None);

        // A copy made here after it is sent...
        scratch.copy("from this Mac");
        assert_eq!(scratch.poll().as_deref(), Some("from this Mac"));

        // ...and what comes back as the same text changes nothing.
        let count = scratch.pasteboard.changeCount();
        scratch.apply("from this Mac");
        assert_eq!(scratch.pasteboard.changeCount(), count);
        assert_eq!(lock(&scratch.state).last_applied.as_deref(), Some("from the other Mac"));
        assert_eq!(scratch.poll(), None);

        // Text applied over a copy that was never looked at: only the applied text is known.
        scratch.copy("missed");
        scratch.apply("newer, from the other Mac");
        assert_eq!(scratch.text().as_deref(), Some("newer, from the other Mac"));
        assert_eq!(scratch.poll(), None);
    }

    #[test]
    fn only_text_of_a_sensible_size_is_sent() {
        let scratch = Scratch::new();

        // Something that is not text.
        scratch.pasteboard.clearContents();
        assert_eq!(scratch.poll(), None);
        assert_eq!(lock(&scratch.state).change_count, scratch.pasteboard.changeCount());

        let just_fits = "a".repeat(TEXT_LIMIT - 1);
        scratch.copy(&just_fits);
        assert_eq!(scratch.poll().map(|text| text.len()), Some(TEXT_LIMIT - 1));

        scratch.copy(&"b".repeat(TEXT_LIMIT));
        assert_eq!(scratch.poll(), None);
        // Bytes count, not characters.
        scratch.copy(&"é".repeat(TEXT_LIMIT / 2));
        assert_eq!(scratch.poll(), None);
        assert_eq!(lock(&scratch.state).last_sent.as_deref(), Some(just_fits.as_str()));
    }

    #[test]
    fn text_survives_the_round_trip() {
        let scratch = Scratch::new();
        let text = "tab\there, a line\nand another\r\n — “quotes”, 日本語, 👩🏽‍💻, and a nul \0 too";
        scratch.apply(text);
        assert_eq!(scratch.text().as_deref(), Some(text));
        scratch.copy(text);
        assert_eq!(scratch.poll(), None);

        let scratch = Scratch::new();
        scratch.copy(text);
        assert_eq!(scratch.poll().as_deref(), Some(text));
    }

    #[test]
    fn text_is_compared_as_a_reader_sees_it() {
        assert!(same_text("", ""));
        assert!(same_text("plain", "plain"));
        assert!(!same_text("plain", "Plain"));
        assert!(!same_text("plain", "plain "));
        assert!(!same_text("", "\u{200d}"));
        assert!(!same_text("a", "a\0"));
        // é as one character, and as e with a combining acute accent.
        assert!(same_text("caf\u{e9}", "cafe\u{301}"));
        assert!(!same_text("caf\u{e9}", "cafe"));
        // Compatibility forms are different text: the ligature is not the two letters.
        assert!(!same_text("\u{fb01}", "fi"));
        // The Kelvin sign is the letter K, though only one of them is ASCII.
        assert!(same_text("300 \u{212a}", "300 K"));
        assert!(!same_text("300 \u{212a}", "300 k"));
        // A Hangul syllable and its parts; the ångström sign and the letter; marks in another order.
        assert!(same_text("\u{1100}\u{1161}", "\u{ac00}"));
        assert!(same_text("\u{212b}", "\u{c5}"));
        assert!(same_text("a\u{301}\u{323}", "a\u{323}\u{301}"));
        assert!(same_text("\u{37e}", ";"));

        // So a copy that differs from what was applied only in that way is not sent back.
        let scratch = Scratch::new();
        scratch.apply("caf\u{e9}");
        scratch.copy("cafe\u{301}");
        assert_eq!(scratch.poll(), None);
        let count = scratch.pasteboard.changeCount();
        scratch.apply("caf\u{e9}");
        assert_eq!(scratch.pasteboard.changeCount(), count);
    }
}
