//! The display manager, as far as it goes without a display being made: making one rearranges
//! the screens of whoever is at this Mac, and needs the main thread's run loop besides (see
//! `examples/display_check.rs` for what runs with one).
#![cfg(target_os = "macos")]

use std::thread;

use remotemac_macos::display::HostDisplayManager;

#[test]
fn there_is_one_manager_and_any_thread_may_have_it() {
    fn shareable<T: Send + Sync + 'static>(_: &T) {}
    let here = HostDisplayManager::shared();
    shareable(here);
    let there = thread::spawn(|| HostDisplayManager::shared() as *const HostDisplayManager as usize).join().unwrap();
    assert_eq!(here as *const HostDisplayManager as usize, there);
}

#[test]
fn whether_displays_can_be_made_does_not_change() {
    let available = HostDisplayManager::is_available();
    eprintln!("can make displays: {available}");
    assert_eq!(HostDisplayManager::is_available(), available);
    assert_eq!(thread::spawn(HostDisplayManager::is_available).join().unwrap(), available);
}

#[test]
fn nothing_is_made_until_a_viewer_needs_it() {
    assert_eq!(HostDisplayManager::current_id(), 0);
}

/// With no display made there is nothing for the main thread to do: a session leaving, and
/// sharing being switched off and on, return at once — here, where no run loop is running.
#[test]
fn with_nothing_made_leaving_and_switching_off_need_no_main_thread() {
    let manager = HostDisplayManager::shared();
    manager.release(7);
    manager.set_sharing(false);
    manager.release(8);
    manager.set_sharing(true);
    manager.set_sharing(true);
    assert_eq!(HostDisplayManager::current_id(), 0);
}

#[test]
fn other_displays_are_left_alone_only_when_asked() {
    let manager = HostDisplayManager::shared();
    let from_the_environment = std::env::var_os("REMOTEMAC_DISPLAY_EXTEND").is_some();
    assert_eq!(manager.leaves_other_displays_alone(), from_the_environment);
    manager.set_leaves_other_displays_alone(true);
    assert!(manager.leaves_other_displays_alone());
    manager.set_leaves_other_displays_alone(false);
    assert!(!manager.leaves_other_displays_alone());
    manager.set_leaves_other_displays_alone(from_the_environment);
}
