//! Keeping two Macs' clipboards the same (text only).
//! (Port of `App/Sources/Shared/ClipboardSync.swift`.)

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr::NonNull;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use block2::RcBlock;
use objc2::rc::{Retained, autoreleasepool};
use objc2_app_kit::{NSPasteboard, NSPasteboardTypeString};
use objc2_foundation::{NSRunLoop, NSRunLoopCommonModes, NSString, NSTimer};

use crate::util::on_main;

/// How often the clipboard is looked at, in seconds.
const POLL_INTERVAL: f64 = 0.4;

/// Text of this many bytes of UTF-8 or more is not sent.
const TEXT_LIMIT: usize = 1_000_000;

/// For this long after text crossed between the two Macs, the same text turning up on this
/// one's clipboard again is taken for an echo of it (a clipboard manager rewriting what it
/// was handed, an app that writes a copy twice) and not sent. After that it is a copy like
/// any other: the other Mac's clipboard may have moved on since, to something it never said.
const ECHO_WINDOW: Duration = Duration::from_secs(2);

/// Plain-text clipboard sync between the two Macs.
pub struct ClipboardSync {
    state: Arc<Mutex<State>>,
}

struct State {
    timer: Option<Retained<NSTimer>>,
    change_count: isize,
    /// The text the two clipboards last had in common, and since when: what was last sent or
    /// last taken, whichever came later. One thing, not one for each direction: text sent a
    /// while ago says nothing about the other Mac's clipboard once it has sent text of its own.
    agreed: Option<(String, Instant)>,
    /// Who is told of text copied here, while the clipboard is being watched.
    on_local_copy: Option<Arc<dyn Fn(String) + Send + Sync>>,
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
        Self { state: Arc::new(Mutex::new(State { timer: None, change_count, agreed: None, on_local_copy: None, name: name.map(String::from) })) }
    }

    /// From here on, the pasteboard of this name (or, with none, the clipboard). What was on
    /// the one before is forgotten; what is on this one already is not taken for a new copy.
    pub fn keep(&self, name: Option<&str>) {
        let change_count = autoreleasepool(|_| board(name).changeCount());
        let mut state = lock(&self.state);
        if state.name.as_deref() != name {
            state.name = name.map(String::from);
            state.change_count = change_count;
            state.agreed = None;
        }
    }

    /// Start watching the clipboard. `on_local_copy` is called (on the main thread) with text
    /// copied on this Mac — not with what [`apply`](Self::apply) put there. May be called from
    /// any thread.
    pub fn start(&self, on_local_copy: impl Fn(String) + Send + Sync + 'static) {
        let state = Arc::clone(&self.state);
        on_main(move || {
            stop_timer(&state);
            let name = lock(&state).name.clone();
            {
                let mut state = lock(&state);
                state.change_count = board(name.as_deref()).changeCount();
                state.on_local_copy = Some(Arc::new(on_local_copy));
            }
            // The timer does not keep the state alive: once the `ClipboardSync` is gone it has
            // nothing to do.
            let weak = Arc::downgrade(&state);
            let block = RcBlock::new(move |_: NonNull<NSTimer>| {
                let Some(state) = weak.upgrade() else { return };
                // The run loop called: a panic must not unwind into it.
                if catch_unwind(AssertUnwindSafe(|| look(&state))).is_err() {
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

    /// Look at the clipboard now, not at the timer's next turn: whoever is about to send the
    /// other Mac a key or a click calls this first, so that a paste there has what was copied
    /// here a moment ago. Does nothing unless the clipboard is being watched. Main thread.
    pub fn look_now(&self) {
        look(&self.state);
    }

    /// The same from any thread, soon: for when something has just been done on this Mac
    /// that may have copied (a ⌘C typed from the other one).
    pub fn look_soon(&self) {
        let state = Arc::clone(&self.state);
        on_main(move || look(&state));
    }

    /// Tell of the text that is on the clipboard already, as if it had just been copied: for a
    /// Mac that has only now come to share this clipboard, and has none of what was copied
    /// here before it did. Does nothing unless the clipboard is being watched ([`start`]
    /// first), or it holds no text that may be sent. May be called from any thread.
    ///
    /// [`start`]: Self::start
    pub fn offer(&self) {
        let state = Arc::clone(&self.state);
        on_main(move || {
            let (name, on_local_copy) = {
                let state = lock(&state);
                (state.name.clone(), state.on_local_copy.clone())
            };
            let Some(on_local_copy) = on_local_copy else { return };
            if let Some(text) = text_to_offer(&board(name.as_deref()), &state) {
                on_local_copy(text);
            }
        });
    }

    /// Put text copied on the other Mac on this one's clipboard. May be called from any thread.
    pub fn apply(&self, text: &str) {
        self.apply_then(text, || {});
    }

    /// The same, and `then` (on the main thread) once it is there: whatever has to come after
    /// it, such as the keys of a paste that followed it here.
    pub fn apply_then(&self, text: &str, then: impl FnOnce() + Send + 'static) {
        let state = Arc::clone(&self.state);
        let text = text.to_owned();
        on_main(move || {
            let name = lock(&state).name.clone();
            put(&board(name.as_deref()), &state, text);
            then();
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
    let (timer, _on_local_copy) = {
        let mut state = lock(state);
        (state.timer.take(), state.on_local_copy.take())
    };
    if let Some(timer) = timer {
        timer.invalidate();
    }
}

/// What the timer does, and whoever can't wait for it: tells of text copied here since the
/// last look. Main thread.
fn look(state: &Mutex<State>) {
    let (name, on_local_copy) = {
        let state = lock(state);
        (state.name.clone(), state.on_local_copy.clone())
    };
    // Not being watched: what is copied meanwhile is not this Mac's to send.
    let Some(on_local_copy) = on_local_copy else { return };
    if let Some(text) = copied_text(&board(name.as_deref()), state) {
        on_local_copy(text);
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
    // Skip what has only just crossed, in either direction, so the two ends never ping-pong.
    // (Text too long to send is ruled out first: comparing it would be work for nothing.)
    if text.len() >= TEXT_LIMIT || is_echo(&state, &text) {
        return None;
    }
    state.agreed = Some((text.clone(), Instant::now()));
    Some(text)
}

/// Whether `text` is what the two clipboards came to share a moment ago.
fn is_echo(state: &State, text: &str) -> bool {
    state.agreed.as_ref().is_some_and(|(agreed, since)| since.elapsed() < ECHO_WINDOW && same_text(text, agreed))
}

/// What [`ClipboardSync::offer`] tells of: the text on the pasteboard, whenever it was copied,
/// unless it is what has only just crossed. From here on it is what the two have in common.
fn text_to_offer(pasteboard: &NSPasteboard, state: &Mutex<State>) -> Option<String> {
    let count = pasteboard.changeCount();
    let text = text_on(pasteboard);
    let mut state = lock(state);
    state.change_count = count;
    let text = text.filter(|text| text.len() < TEXT_LIMIT && !is_echo(&state, text))?;
    state.agreed = Some((text.clone(), Instant::now()));
    Some(text)
}

/// Put text that was copied on the other Mac on a pasteboard, unless it is there already.
fn put(pasteboard: &NSPasteboard, state: &Mutex<State>, text: String) {
    if text_on(pasteboard).is_some_and(|current| same_text(&text, &current)) {
        // Both have it, however it got here.
        lock(state).agreed = Some((text, Instant::now()));
        return;
    }
    let ns_text = NSString::from_str(&text);
    lock(state).agreed = Some((text, Instant::now()));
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
                agreed: None,
                on_local_copy: None,
                name: None,
            });
            Self { pasteboard, state }
        }

        /// What the two clipboards are taken to have in common.
        fn agreed(&self) -> Option<String> {
            lock(&self.state).agreed.as_ref().map(|(text, _)| text.clone())
        }

        /// Time passes: what crossed last did so long enough ago to be no echo.
        fn later(&self) {
            if let Some((_, since)) = lock(&self.state).agreed.as_mut() {
                *since -= ECHO_WINDOW;
            }
        }

        fn offer(&self) -> Option<String> {
            text_to_offer(&self.pasteboard, &self.state)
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
        assert_eq!(lock(&sync.state).agreed.as_ref().map(|(text, _)| text.as_str()), Some("copied there"));
        let other = format!("{name}-other");
        sync.keep(Some(&other));
        assert_eq!(lock(&sync.state).name.as_deref(), Some(other.as_str()));
        assert!(lock(&sync.state).agreed.is_none());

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
        assert_eq!(scratch.agreed().as_deref(), Some("from this Mac"));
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
        assert_eq!(scratch.agreed().as_deref(), Some(just_fits.as_str()));
    }

    #[test]
    fn text_copied_again_is_sent_again_once_the_other_clipboard_has_moved_on() {
        // Copied here and sent; then the other Mac copies something of its own, which is
        // taken; then the first text is copied here again. The other Mac no longer has it.
        let scratch = Scratch::new();
        scratch.copy("fn main() {}");
        assert_eq!(scratch.poll().as_deref(), Some("fn main() {}"));
        scratch.apply("from the other Mac");
        scratch.copy("fn main() {}");
        assert_eq!(scratch.poll().as_deref(), Some("fn main() {}"));

        // And the other way about: text taken from the other Mac, a copy made here and sent,
        // then that first text copied here by hand.
        let scratch = Scratch::new();
        scratch.apply("theirs");
        scratch.copy("mine");
        assert_eq!(scratch.poll().as_deref(), Some("mine"));
        scratch.copy("theirs");
        assert_eq!(scratch.poll().as_deref(), Some("theirs"));

        // The same text again while it is all that has crossed: an echo for a moment (an app
        // that writes its copy twice), a copy like any other after that, since the other
        // Mac's clipboard may hold something by now that it never sent (a picture, a file).
        let scratch = Scratch::new();
        scratch.copy("again");
        assert_eq!(scratch.poll().as_deref(), Some("again"));
        scratch.copy("again");
        assert_eq!(scratch.poll(), None);
        scratch.later();
        scratch.copy("again");
        assert_eq!(scratch.poll().as_deref(), Some("again"));
        // What was taken is no different.
        scratch.apply("taken");
        scratch.copy("taken");
        assert_eq!(scratch.poll(), None);
        scratch.later();
        scratch.copy("taken");
        assert_eq!(scratch.poll().as_deref(), Some("taken"));
    }

    #[test]
    fn what_was_copied_before_the_other_mac_was_there_can_be_offered() {
        // Copied before anyone was watching: no look reports it...
        let scratch = Scratch::new();
        scratch.copy("copied first");
        lock(&scratch.state).change_count = scratch.pasteboard.changeCount();
        assert_eq!(scratch.poll(), None);
        // ...but it is what a Mac that has just come gets, once.
        assert_eq!(scratch.offer().as_deref(), Some("copied first"));
        assert_eq!(scratch.poll(), None);
        assert_eq!(scratch.offer(), None);
        // The next Mac to come gets it too.
        scratch.later();
        assert_eq!(scratch.offer().as_deref(), Some("copied first"));

        // A copy nobody has looked at yet is offered once, not offered and then reported.
        scratch.copy("copied next");
        assert_eq!(scratch.offer().as_deref(), Some("copied next"));
        assert_eq!(scratch.poll(), None);

        // What the other Mac has just sent is not offered back to it, nor is what isn't text
        // or is too long.
        scratch.apply("theirs");
        assert_eq!(scratch.offer(), None);
        scratch.pasteboard.clearContents();
        assert_eq!(scratch.offer(), None);
        scratch.copy(&"b".repeat(TEXT_LIMIT));
        assert_eq!(scratch.offer(), None);
        assert_eq!(scratch.agreed().as_deref(), Some("theirs"));
    }

    #[test]
    fn a_look_tells_whoever_is_watching_and_nobody_once_it_stops() {
        let scratch = Scratch::new();
        // A look finds its pasteboard by name: this one's, never the clipboard's.
        lock(&scratch.state).name = Some(scratch.pasteboard.name().to_string());
        let told = Arc::new(Mutex::new(Vec::new()));
        // Not watched: a look reports nothing.
        scratch.copy("before");
        look(&scratch.state);
        assert_eq!(lock(&scratch.state).change_count, scratch.pasteboard.changeCount() - 1);
        lock(&scratch.state).change_count = scratch.pasteboard.changeCount();
        let sink = told.clone();
        lock(&scratch.state).on_local_copy = Some(Arc::new(move |text| sink.lock().unwrap().push(text)));
        scratch.copy("while watched");
        look(&scratch.state);
        look(&scratch.state);
        assert_eq!(*told.lock().unwrap(), ["while watched"]);
        stop_timer(&scratch.state);
        scratch.copy("after");
        look(&scratch.state);
        assert_eq!(told.lock().unwrap().len(), 1);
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
