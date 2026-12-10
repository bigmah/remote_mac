//! What the system has to say and keep: permissions, the Keychain, opening at login, this
//! Mac's name and its access key.
//! (Port of the parts of `App/Sources/AppModel.swift` that are not about the app's own window.)
//!
//! The questions here that go to the system (the permissions, opening at login) take a while,
//! about 25 ms for all of them together: an app that asks every second should ask off the main
//! thread, where a viewer's input forwarding must never wait.

use std::fs;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::Mutex;

use block2::RcBlock;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{Bool, NSObjectProtocol, ProtocolObject};
use objc2_app_kit::NSWorkspace;
use objc2_av_foundation::{AVAuthorizationStatus, AVCaptureDevice, AVMediaType, AVMediaTypeAudio, AVMediaTypeVideo};
use objc2_core_foundation::{CFBoolean, CFDictionary, CFString};
use objc2_core_graphics::{CGPreflightPostEventAccess, CGPreflightScreenCaptureAccess, CGRequestScreenCaptureAccess};
use objc2_foundation::{
    NSActivityOptions, NSFileManager, NSHomeDirectory, NSProcessInfo, NSSearchPathDirectory, NSSearchPathDomainMask,
    NSString, NSURL,
};
use remotemac_core::AccessKey;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Permission {
    Granted,
    Denied,
    /// Never asked.
    NotDetermined,
}

/// Whether this process may record the screen. Does not ask.
pub fn screen_recording_allowed() -> bool {
    CGPreflightScreenCaptureAccess()
}

/// Ask for Screen Recording (the system shows its prompt, once). True if it is allowed already.
pub fn request_screen_recording() -> bool {
    CGRequestScreenCaptureAccess()
}

/// Whether this process may post keyboard and pointer events (Accessibility). Does not ask.
pub fn accessibility_allowed() -> bool {
    CGPreflightPostEventAccess()
}

/// Ask for Accessibility (the system shows its prompt). True if it is allowed already.
pub fn request_accessibility() -> bool {
    accessibility_trusted(true)
}

// SAFETY: as HIServices' AXUIElement.h declares them: `CFStringRef kAXTrustedCheckOptionPrompt`
// and `Boolean AXIsProcessTrustedWithOptions(CFDictionaryRef options)`, whose options may be null.
#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    static kAXTrustedCheckOptionPrompt: &'static CFString;
    fn AXIsProcessTrustedWithOptions(options: Option<&CFDictionary>) -> u8;
}

/// Whether this process is trusted for Accessibility, with the system telling the user how to
/// allow it if it is not and `prompt` is set.
fn accessibility_trusted(prompt: bool) -> bool {
    // SAFETY: a constant of the framework's, there for as long as the process is.
    let key = unsafe { kAXTrustedCheckOptionPrompt };
    let options = CFDictionary::<CFString, CFBoolean>::from_slices(&[key], &[CFBoolean::new(prompt)]);
    // SAFETY: the options are a valid dictionary of the one key the call knows, with a boolean.
    unsafe { AXIsProcessTrustedWithOptions(Some(options.as_opaque())) != 0 }
}

pub fn camera_permission() -> Permission {
    capture_permission(video())
}

pub fn microphone_permission() -> Permission {
    capture_permission(audio())
}

/// Ask for the camera. `done` is called with the answer, on some thread.
pub fn request_camera(done: impl FnOnce(bool) + Send + 'static) {
    request_capture(video(), done);
}

/// Ask for the microphone. `done` is called with the answer, on some thread.
pub fn request_microphone(done: impl FnOnce(bool) + Send + 'static) {
    request_capture(audio(), done);
}

fn video() -> Option<&'static AVMediaType> {
    // SAFETY: a constant of AVFoundation's, there for as long as the process is.
    unsafe { AVMediaTypeVideo }
}

fn audio() -> Option<&'static AVMediaType> {
    // SAFETY: a constant of AVFoundation's, there for as long as the process is.
    unsafe { AVMediaTypeAudio }
}

fn capture_permission(media_type: Option<&'static AVMediaType>) -> Permission {
    let Some(media_type) = media_type else { return Permission::Denied };
    // SAFETY: the media type is video or audio, the two the method takes.
    match unsafe { AVCaptureDevice::authorizationStatusForMediaType(media_type) } {
        AVAuthorizationStatus::Authorized => Permission::Granted,
        AVAuthorizationStatus::NotDetermined => Permission::NotDetermined,
        _ => Permission::Denied, // denied, or restricted by a profile
    }
}

fn request_capture(media_type: Option<&'static AVMediaType>, done: impl FnOnce(bool) + Send + 'static) {
    match (capture_permission(media_type), media_type) {
        (Permission::Granted, _) => done(true),
        (Permission::NotDetermined, Some(media_type)) => {
            let done = Mutex::new(Some(done));
            let handler = RcBlock::new(move |granted: Bool| {
                let done = done.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take();
                if let Some(done) = done {
                    // The system called, on a queue of its own: a panic must not unwind into it.
                    if catch_unwind(AssertUnwindSafe(|| done(granted.as_bool()))).is_err() {
                        remotemac_core::error!("permission: what was to be done with the answer panicked");
                    }
                }
            });
            // SAFETY: the media type is video or audio, the two the method takes; the block is
            // copied by the system and may be called on any thread, which it allows (it is `Send`).
            unsafe { AVCaptureDevice::requestAccessForMediaType_completionHandler(media_type, &handler) };
        }
        _ => done(false),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsPane {
    ScreenRecording,
    Accessibility,
    Camera,
    Microphone,
    /// Where system extensions are allowed (the camera).
    Extensions,
}

impl SettingsPane {
    fn url(self) -> &'static str {
        match self {
            SettingsPane::ScreenRecording => {
                "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture"
            }
            SettingsPane::Accessibility => {
                "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"
            }
            SettingsPane::Camera => "x-apple.systempreferences:com.apple.preference.security?Privacy_Camera",
            SettingsPane::Microphone => "x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone",
            // General › Login Items & Extensions, at its list of extensions: a camera extension
            // is approved under Camera Extensions there.
            SettingsPane::Extensions => {
                "x-apple.systempreferences:com.apple.LoginItems-Settings.extension?ExtensionItems"
            }
        }
    }
}

/// Open System Settings at a pane.
pub fn open_settings(pane: SettingsPane) {
    autoreleasepool(|_| {
        if let Some(url) = NSURL::URLWithString(&NSString::from_str(pane.url())) {
            NSWorkspace::sharedWorkspace().openURL(&url);
        }
    });
}

/// This Mac's name as its user knows it ("Studio's Mac mini").
pub fn computer_name() -> String {
    autoreleasepool(|_| {
        // `NSHost` is deprecated for looking other hosts up; this Mac's name is still its to give.
        #[allow(deprecated)]
        let name = objc2_foundation::NSHost::currentHost().localizedName();
        name.map_or_else(|| "Mac".to_string(), |name| name.to_string())
    })
}

/// Secrets in the user's Keychain (generic passwords).
pub mod keychain {
    use std::ptr::{self, NonNull};

    use objc2_core_foundation::{CFBoolean, CFData, CFDictionary, CFMutableDictionary, CFRetained, CFString, CFType};
    use objc2_security::{
        SecCopyErrorMessageString, SecItemAdd, SecItemCopyMatching, SecItemDelete, errSecSuccess, kSecAttrAccessible,
        kSecAttrAccessibleAfterFirstUnlock, kSecAttrAccount, kSecAttrService, kSecClass, kSecClassGenericPassword,
        kSecMatchLimit, kSecMatchLimitOne, kSecReturnData, kSecValueData,
    };

    type Attributes = CFRetained<CFMutableDictionary<CFString, CFType>>;

    /// What says which item is meant: a generic password with this service and account.
    fn item(service: &str, account: &str) -> Attributes {
        let item = CFMutableDictionary::<CFString, CFType>::empty();
        // SAFETY: constants of the Security framework's, there for as long as the process is.
        let (class, generic_password, service_key, account_key) =
            unsafe { (kSecClass, kSecClassGenericPassword, kSecAttrService, kSecAttrAccount) };
        item.set(class, generic_password);
        item.set(service_key, &CFString::from_str(service));
        item.set(account_key, &CFString::from_str(account));
        item
    }

    fn untyped(attributes: &Attributes) -> &CFDictionary {
        let attributes: &CFDictionary<CFString, CFType> = attributes;
        attributes.as_opaque()
    }

    fn message(status: i32) -> String {
        // SAFETY: the second argument is reserved and is to be null.
        match unsafe { SecCopyErrorMessageString(status, ptr::null_mut()) } {
            Some(text) => format!("{text} ({status})"),
            None => format!("Keychain error {status}"),
        }
    }

    /// Store `secret` under `service` and `account`, replacing what was there.
    pub fn save(service: &str, account: &str, secret: &str) -> Result<(), String> {
        let item = item(service, account);
        // SAFETY: a dictionary of the keys and the kinds of value the call documents.
        unsafe { SecItemDelete(untyped(&item)) };
        // SAFETY: constants of the Security framework's, there for as long as the process is.
        let (data_key, accessible_key, after_first_unlock) =
            unsafe { (kSecValueData, kSecAttrAccessible, kSecAttrAccessibleAfterFirstUnlock) };
        item.set(data_key, &CFData::from_bytes(secret.as_bytes()));
        item.set(accessible_key, after_first_unlock);
        // SAFETY: a dictionary of the keys and the kinds of value the call documents; no result
        // is asked for.
        let status = unsafe { SecItemAdd(untyped(&item), ptr::null_mut()) };
        if status == errSecSuccess { Ok(()) } else { Err(message(status)) }
    }

    pub fn load(service: &str, account: &str) -> Option<String> {
        let query = item(service, account);
        // SAFETY: constants of the Security framework's, there for as long as the process is.
        let (return_data, limit, one) = unsafe { (kSecReturnData, kSecMatchLimit, kSecMatchLimitOne) };
        query.set(return_data, CFBoolean::new(true));
        query.set(limit, one);
        let mut result: *const CFType = ptr::null();
        // SAFETY: a dictionary of the keys and the kinds of value the call documents, and a
        // valid place for the result.
        let status = unsafe { SecItemCopyMatching(untyped(&query), &mut result) };
        // SAFETY: what the call gave back (if anything) is an object it made for us to release.
        let result = unsafe { CFRetained::from_raw(NonNull::new(result.cast_mut())?) };
        if status != errSecSuccess {
            return None;
        }
        String::from_utf8(result.downcast_ref::<CFData>()?.to_vec()).ok()
    }

    pub fn delete(service: &str, account: &str) {
        // SAFETY: a dictionary of the keys and the kinds of value the call documents.
        unsafe { SecItemDelete(untyped(&item(service, account))) };
    }
}

/// Opening the app when the user logs in (`SMAppService`). Only an app in a bundle can.
pub mod login_item {
    use objc2::rc::autoreleasepool;
    use objc2_service_management::{SMAppService, SMAppServiceStatus};

    pub fn is_enabled() -> bool {
        // SAFETY: no arguments; the main app's service is there for any process to ask about.
        autoreleasepool(|_| unsafe { SMAppService::mainAppService().status() } == SMAppServiceStatus::Enabled)
    }

    pub fn set_enabled(enabled: bool) -> Result<(), String> {
        autoreleasepool(|_| {
            // SAFETY: no arguments; the main app's service is there for any process to ask for.
            let service = unsafe { SMAppService::mainAppService() };
            // SAFETY: a valid service; a failure comes back as the error.
            let result =
                unsafe { if enabled { service.registerAndReturnError() } else { service.unregisterAndReturnError() } };
            result.map_err(|error| {
                let message = error.localizedDescription().to_string();
                remotemac_core::error!("launch at login: {message}");
                message
            })
        })
    }
}

/// The key a viewer must hold to control this Mac, kept in a file only its user can read.
///
/// A private file (owner-only) rather than the Keychain: a host has to come up unattended — at
/// login, after an update — and a Keychain permission prompt on a Mac nobody is sitting at would
/// lock its owner out.
pub struct HostKeyStore {
    pub path: PathBuf,
}

impl HostKeyStore {
    /// `~/Library/Application Support/RemoteMac/access-key`: the one the Swift app uses, so
    /// that either may host with the same key.
    pub fn standard() -> Self {
        let base = autoreleasepool(|_| {
            NSFileManager::defaultManager()
                .URLsForDirectory_inDomains(
                    NSSearchPathDirectory::ApplicationSupportDirectory,
                    NSSearchPathDomainMask::UserDomainMask,
                )
                .firstObject()
                .and_then(|url| url.path())
                .map(|path| PathBuf::from(path.to_string()))
                .unwrap_or_else(|| PathBuf::from(NSHomeDirectory().to_string()).join("Library/Application Support"))
        });
        Self { path: base.join("RemoteMac").join("access-key") }
    }

    pub fn at(path: PathBuf) -> Self {
        Self { path }
    }

    /// The key in the file, as it is shown (`XXXXX-XXXXX-XXXXX-XXXXX`). `None` if there is no
    /// file or what is in it is not a key.
    pub fn load(&self) -> Option<String> {
        let text = fs::read_to_string(&self.path).ok()?;
        let key = text.trim();
        AccessKey::is_valid(key).then(|| AccessKey::format(key))
    }

    /// Write a key to the file, making the file and its directory if need be, for the user
    /// alone. False if it could not be written.
    pub fn save(&self, key: &str) -> bool {
        if let Some(directory) = self.path.parent() {
            let _ = fs::DirBuilder::new().recursive(true).mode(0o700).create(directory);
        }
        let opened = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .custom_flags(libc::O_NOFOLLOW)
            .mode(0o600)
            .open(&self.path);
        let Ok(mut file) = opened else { return false };
        // In case the file already existed with wider permissions.
        let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
        file.write_all(format!("{key}\n").as_bytes()).is_ok()
    }

    /// The key, made and saved first if there is none yet.
    pub fn load_or_create(&self) -> String {
        self.load().unwrap_or_else(|| self.regenerate())
    }

    /// A new key in place of the old: viewers holding the old one can no longer connect.
    pub fn regenerate(&self) -> String {
        let fresh = AccessKey::generate();
        if !self.save(&fresh) {
            remotemac_core::error!("access key: could not be saved to {}", self.path.display());
        }
        fresh
    }
}

/// Tells the system the Mac is in use for something that must not be put to sleep or slowed
/// down, until it is dropped.
pub struct Activity {
    token: Retained<ProtocolObject<dyn NSObjectProtocol>>,
}

// SAFETY: the token is an object that is only ever kept and handed back to `NSProcessInfo`,
// whose activity calls may be made from any thread.
unsafe impl Send for Activity {}
// SAFETY: as above; nothing can be done with the token through a shared reference.
unsafe impl Sync for Activity {}

impl Activity {
    /// For a host while a viewer is connected ("RemoteMac session with <viewer>"): the work is
    /// the user's own and must not be delayed, and the display must not go to sleep: a sleeping
    /// display captures as black.
    pub fn begin(reason: &str) -> Self {
        Self::with(
            NSActivityOptions::UserInitiated
                | NSActivityOptions::IdleDisplaySleepDisabled
                | NSActivityOptions::LatencyCritical,
            reason,
        )
    }

    /// For a viewer while it is connected ("RemoteMac viewing <host>"): timers and queues there
    /// pace what reaches the screen, so no App Nap and no timer coalescing.
    pub fn begin_viewing(reason: &str) -> Self {
        Self::with(NSActivityOptions::UserInitiated | NSActivityOptions::LatencyCritical, reason)
    }

    /// For as long as this Mac is shared, viewer or no viewer ("RemoteMac is sharing this
    /// Mac"): a Mac that is being shared must stay reachable, so don't let it idle-sleep (the
    /// display still may).
    pub fn begin_sharing(reason: &str) -> Self {
        Self::with(NSActivityOptions::IdleSystemSleepDisabled, reason)
    }

    fn with(options: NSActivityOptions, reason: &str) -> Self {
        let token = autoreleasepool(|_| {
            NSProcessInfo::processInfo().beginActivityWithOptions_reason(options, &NSString::from_str(reason))
        });
        Self { token }
    }
}

impl Drop for Activity {
    fn drop(&mut self) {
        // SAFETY: the token is what `beginActivityWithOptions:reason:` gave, ended this once.
        autoreleasepool(|_| unsafe { NSProcessInfo::processInfo().endActivity(&self.token) });
    }
}

// Nothing here asks for a permission or opens System Settings.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_panes_are_where_the_swift_app_opens_them() {
        assert_eq!(
            SettingsPane::ScreenRecording.url(),
            "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture"
        );
        assert_eq!(
            SettingsPane::Accessibility.url(),
            "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"
        );
        assert_eq!(
            SettingsPane::Camera.url(),
            "x-apple.systempreferences:com.apple.preference.security?Privacy_Camera"
        );
        assert_eq!(
            SettingsPane::Microphone.url(),
            "x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone"
        );
        assert_eq!(
            SettingsPane::Extensions.url(),
            "x-apple.systempreferences:com.apple.LoginItems-Settings.extension?ExtensionItems"
        );
        // Each is something `open_settings` can hand to the system.
        for pane in [
            SettingsPane::ScreenRecording,
            SettingsPane::Accessibility,
            SettingsPane::Camera,
            SettingsPane::Microphone,
            SettingsPane::Extensions,
        ] {
            let url = NSURL::URLWithString(&NSString::from_str(pane.url())).expect("a URL");
            assert_eq!(url.scheme().map(|scheme| scheme.to_string()).as_deref(), Some("x-apple.systempreferences"));
        }
    }

    #[test]
    fn accessibility_can_be_asked_about_without_asking_for_it() {
        // With the prompt off this only looks, the same as `AXIsProcessTrusted`.
        let trusted = accessibility_trusted(false);
        println!("accessibility: trusted={trusted} may post events={}", accessibility_allowed());
    }
}
