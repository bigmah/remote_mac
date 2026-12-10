//! `system`: what can be tried without asking the user for anything. Nothing here calls a
//! `request_*` function, `open_settings` or `login_item::set_enabled`, and the standard key file
//! is never opened: the key store is tried in a directory of its own.
//!
//!     cargo test -p remotemac-macos --test system -- --nocapture

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;

use remotemac_core::AccessKey;
use remotemac_macos::system::{self, Activity, HostKeyStore, Permission, SettingsPane, keychain, login_item};

/// A directory of this test's own, removed when the test is over.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("remotemac-system-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn mode(path: &std::path::Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o7777
}

#[test]
fn types_can_be_shared_between_threads() {
    fn shared<T: Send + Sync>() {}
    shared::<Activity>();
    shared::<HostKeyStore>();
    shared::<Permission>();
    shared::<SettingsPane>();
}

/// The functions that ask the user for something are not called here, only made sure of: that
/// they are there with these signatures and that what they call in the system links.
#[test]
fn asking_functions_are_there() {
    let screen_recording: fn() -> bool = system::request_screen_recording;
    let accessibility: fn() -> bool = system::request_accessibility;
    let camera: fn(fn(bool)) = system::request_camera;
    let microphone: fn(fn(bool)) = system::request_microphone;
    let settings: fn(SettingsPane) = system::open_settings;
    let at_login: fn(bool) -> Result<(), String> = login_item::set_enabled;
    std::hint::black_box((screen_recording, accessibility, camera, microphone, settings, at_login));
}

#[test]
fn what_the_system_says() {
    let name = system::computer_name();
    println!("computer name: {name:?}");
    assert!(!name.is_empty());

    println!("screen recording allowed: {}", system::screen_recording_allowed());
    println!("accessibility allowed: {}", system::accessibility_allowed());
    println!("camera: {:?}", system::camera_permission());
    println!("microphone: {:?}", system::microphone_permission());
    println!("opens at login: {}", login_item::is_enabled());

    // Asking twice gives the same answer: nothing here changes anything.
    assert_eq!(system::camera_permission(), system::camera_permission());
    assert_eq!(system::microphone_permission(), system::microphone_permission());
    assert_eq!(system::computer_name(), name);
}

#[test]
fn the_standard_key_file_is_the_swift_apps() {
    // Only where it is: the file itself is the user's real key and is not touched.
    let store = HostKeyStore::standard();
    println!("standard key file: {}", store.path.display());
    assert!(store.path.is_absolute());
    assert!(store.path.ends_with("Library/Application Support/RemoteMac/access-key"), "{}", store.path.display());
    // SAFETY: getpwuid's result is read at once and not kept; no other thread here uses it.
    let home = unsafe {
        let entry = libc::getpwuid(libc::getuid());
        assert!(!entry.is_null());
        std::ffi::CStr::from_ptr((*entry).pw_dir).to_str().unwrap().to_owned()
    };
    assert_eq!(store.path, PathBuf::from(home).join("Library/Application Support/RemoteMac/access-key"));
}

#[test]
fn a_key_is_made_once_and_kept() {
    let scratch = Scratch::new("made-once");
    // Neither the directory nor the ones above it exist yet.
    let store = HostKeyStore::at(scratch.0.join("Application Support/RemoteMac/access-key"));
    assert_eq!(store.load(), None);

    let key = store.load_or_create();
    assert!(AccessKey::is_valid(&key));
    assert_eq!(key, AccessKey::format(&key));
    assert_eq!(key.len(), 23);

    // The file is the key and a newline, for its user alone, in a directory for its user alone.
    assert_eq!(fs::read(&store.path).unwrap(), format!("{key}\n").into_bytes());
    assert_eq!(mode(&store.path), 0o600);
    assert_eq!(mode(store.path.parent().unwrap()), 0o700);

    // It is the same key from then on, whoever asks.
    assert_eq!(store.load_or_create(), key);
    assert_eq!(store.load().as_deref(), Some(key.as_str()));
    assert_eq!(HostKeyStore::at(store.path.clone()).load_or_create(), key);

    // A new key replaces it.
    let fresh = store.regenerate();
    assert_ne!(fresh, key);
    assert!(AccessKey::is_valid(&fresh));
    assert_eq!(fs::read(&store.path).unwrap(), format!("{fresh}\n").into_bytes());
    assert_eq!(store.load_or_create(), fresh);
    assert_eq!(mode(&store.path), 0o600);
}

#[test]
fn a_key_file_is_read_as_the_swift_app_reads_it() {
    let scratch = Scratch::new("read");
    let store = HostKeyStore::at(scratch.0.join("access-key"));

    // As the Swift app writes it.
    fs::write(&store.path, "ABCDE-FGHJK-LMNPQ-RSTUV\n").unwrap();
    assert_eq!(store.load().as_deref(), Some("ABCDE-FGHJK-LMNPQ-RSTUV"));
    assert_eq!(store.load_or_create(), "ABCDE-FGHJK-LMNPQ-RSTUV");
    // Reading changes nothing in the file.
    assert_eq!(fs::read(&store.path).unwrap(), b"ABCDE-FGHJK-LMNPQ-RSTUV\n");

    // Written loosely by hand: it is the same key, shown the usual way.
    fs::write(&store.path, "  abcde fghjk lmnpq rstuv \r\n\n").unwrap();
    assert_eq!(store.load().as_deref(), Some("ABCDE-FGHJK-LMNPQ-RSTUV"));
    fs::write(&store.path, "ABCDEFGHJKLMNPQRSTUV").unwrap();
    assert_eq!(store.load().as_deref(), Some("ABCDE-FGHJK-LMNPQ-RSTUV"));

    // Not a key: too short, empty, not text. A new one is made in its place.
    for junk in [&b"ABCDE-FGHJK-LMNPQ-RSTU\n"[..], b"", b"\xff\xfe\x00ABCDE-FGHJK-LMNPQ-RSTUV"] {
        fs::write(&store.path, junk).unwrap();
        assert_eq!(store.load(), None, "{junk:?}");
    }
    let key = store.load_or_create();
    assert!(AccessKey::is_valid(&key));
    assert_eq!(fs::read(&store.path).unwrap(), format!("{key}\n").into_bytes());
}

#[test]
fn a_key_file_is_kept_private() {
    let scratch = Scratch::new("private");
    let store = HostKeyStore::at(scratch.0.join("access-key"));

    // A file that was there with wider permissions is narrowed when it is written.
    fs::write(&store.path, "old").unwrap();
    fs::set_permissions(&store.path, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(store.save("ABCDE-FGHJK-LMNPQ-RSTUV"));
    assert_eq!(mode(&store.path), 0o600);
    assert_eq!(fs::read(&store.path).unwrap(), b"ABCDE-FGHJK-LMNPQ-RSTUV\n");
    // A longer key before, a shorter one now: nothing of the old is left.
    assert!(store.save("X"));
    assert_eq!(fs::read(&store.path).unwrap(), b"X\n");

    // A directory that was there keeps the permissions it had.
    assert_eq!(mode(&scratch.0) & 0o700, 0o700);
    let before = mode(&scratch.0);
    assert!(store.save("ABCDE-FGHJK-LMNPQ-RSTUV"));
    assert_eq!(mode(&scratch.0), before);

    // A link in the file's place is not followed: nothing is written through it.
    let elsewhere = scratch.0.join("elsewhere");
    fs::write(&elsewhere, "untouched").unwrap();
    let linked = HostKeyStore::at(scratch.0.join("linked-key"));
    std::os::unix::fs::symlink(&elsewhere, &linked.path).unwrap();
    assert!(!linked.save("ABCDE-FGHJK-LMNPQ-RSTUV"));
    assert_eq!(fs::read(&elsewhere).unwrap(), b"untouched");
    // The key is still made and used for this run, as in the Swift app; it is just not kept.
    let key = linked.regenerate();
    assert!(AccessKey::is_valid(&key));
    assert_eq!(fs::read(&elsewhere).unwrap(), b"untouched");

    // Somewhere that cannot be written at all.
    let nowhere = HostKeyStore::at(scratch.0.join("elsewhere/RemoteMac/access-key"));
    assert!(!nowhere.save("ABCDE-FGHJK-LMNPQ-RSTUV"));
    assert_eq!(nowhere.load(), None);
    assert!(AccessKey::is_valid(&nowhere.load_or_create()));
}

/// One item, under a service nobody else uses, deleted again whatever happens.
#[test]
fn keychain_keeps_a_secret() {
    struct Cleanup(String);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            keychain::delete(&self.0, "Studio's Mac mini");
            keychain::delete(&self.0, "another host");
        }
    }
    let service = format!("com.remotemac.test.{}", std::process::id());
    let cleanup = Cleanup(service.clone());
    let account = "Studio's Mac mini";

    assert_eq!(keychain::load(&service, account), None);
    keychain::delete(&service, account); // nothing there: nothing happens

    keychain::save(&service, account, "ABCDEFGHJKLMNPQRSTUV").expect("saving to the Keychain");
    assert_eq!(keychain::load(&service, account).as_deref(), Some("ABCDEFGHJKLMNPQRSTUV"));
    // Another account under the same service is another item.
    assert_eq!(keychain::load(&service, "another host"), None);

    // Saving again replaces what was there.
    keychain::save(&service, account, "22222333334444455555 — ünïcödé").expect("saving to the Keychain again");
    assert_eq!(keychain::load(&service, account).as_deref(), Some("22222333334444455555 — ünïcödé"));

    // The item is what the Swift app's would be: a generic password with this service and
    // account. (`security` is asked for its attributes only, not the secret.)
    let found = Command::new("/usr/bin/security")
        .args(["find-generic-password", "-s", &service, "-a", account])
        .output()
        .expect("running security");
    let described = String::from_utf8_lossy(&found.stdout);
    assert!(found.status.success(), "{}", String::from_utf8_lossy(&found.stderr));
    println!("{}", described.replace(&service, "SERVICE"));
    assert!(described.contains("class: \"genp\""), "{described}");
    assert!(described.contains(&format!("\"svce\"<blob>=\"{service}\"")), "{described}");
    assert!(described.contains("\"acct\"<blob>=\"Studio's Mac mini\""), "{described}");

    keychain::delete(&service, account);
    assert_eq!(keychain::load(&service, account), None);
    let found = Command::new("/usr/bin/security")
        .args(["find-generic-password", "-s", &service])
        .output()
        .expect("running security");
    assert!(!found.status.success(), "the test's item is still in the Keychain");
    drop(cleanup);
}

/// The power assertions this process holds that are named `reason`, by type, as `pmset` lists them.
fn assertions_named(reason: &str) -> Vec<String> {
    let listed = Command::new("/usr/bin/pmset").args(["-g", "assertions"]).output().expect("running pmset");
    String::from_utf8_lossy(&listed.stdout)
        .lines()
        .filter(|line| line.contains(&format!("pid {}(", std::process::id())) && line.contains(reason))
        .filter_map(|line| line.split_whitespace().find(|word| word.starts_with("Prevent")).map(str::to_owned))
        .collect()
}

#[test]
fn an_activity_lasts_until_it_is_dropped() {
    let pid = std::process::id();

    // A host with a viewer: neither the Mac nor its display may idle to sleep.
    let reason = format!("RemoteMac test session {pid}");
    let activity = Activity::begin(&reason);
    let mut held = assertions_named(&reason);
    held.sort();
    println!("session: {held:?}");
    assert_eq!(held, ["PreventUserIdleDisplaySleep", "PreventUserIdleSystemSleep"]);
    drop(activity);
    assert_eq!(assertions_named(&reason), Vec::<String>::new());

    // A viewer: the Mac stays awake, its display may sleep.
    let reason = format!("RemoteMac test viewing {pid}");
    let activity = Activity::begin_viewing(&reason);
    let held = assertions_named(&reason);
    println!("viewing: {held:?}");
    assert_eq!(held, ["PreventUserIdleSystemSleep"]);
    // Ended from another thread than it was begun on.
    std::thread::spawn(move || drop(activity)).join().unwrap();
    assert_eq!(assertions_named(&reason), Vec::<String>::new());

    // Sharing with nobody connected: the same for the Mac, the display may sleep.
    let reason = format!("RemoteMac test sharing {pid}");
    let activity = Activity::begin_sharing(&reason);
    let held = assertions_named(&reason);
    println!("sharing: {held:?}");
    assert_eq!(held, ["PreventUserIdleSystemSleep"]);
    drop(activity);
    assert_eq!(assertions_named(&reason), Vec::<String>::new());
}
