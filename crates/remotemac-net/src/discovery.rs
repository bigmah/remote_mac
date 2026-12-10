//! Finding hosts on the local network, and being found: Bonjour, through the system's
//! mDNSResponder (`dns_sd.h`). On systems without it nothing is ever found, and advertising
//! does nothing.

use std::io;
use std::net::SocketAddr;

/// A host announcing itself on the local network.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DiscoveredHost {
    /// The name it announces: what to show, and what to [`resolve`] to reach it.
    pub name: String,
    pub domain: String,
}

/// Looks for hosts for as long as it lives.
pub struct Browser {
    #[cfg(target_vendor = "apple")]
    _service: sys::Service,
}

impl Browser {
    /// `on_change` is called (on a thread of the browser's own) with every host in sight,
    /// sorted by name, whenever that changes. `excluding`: a name to leave out (this Mac's own).
    pub fn start(excluding: Option<String>, on_change: impl Fn(Vec<DiscoveredHost>) + Send + 'static) -> io::Result<Self> {
        #[cfg(target_vendor = "apple")]
        {
            Ok(Self { _service: sys::browse(excluding, Box::new(on_change))? })
        }
        #[cfg(not(target_vendor = "apple"))]
        {
            let _ = (excluding, on_change);
            Ok(Self {})
        }
    }
}

/// Announces a host for as long as it lives.
pub struct Advertiser {
    #[cfg(target_vendor = "apple")]
    _service: sys::Service,
}

impl Advertiser {
    /// `name`: what viewers are shown (`None`: the computer's name). `port`: where the host listens.
    pub fn start(name: Option<&str>, port: u16) -> io::Result<Self> {
        #[cfg(target_vendor = "apple")]
        {
            Ok(Self { _service: sys::register(name, port)? })
        }
        #[cfg(not(target_vendor = "apple"))]
        {
            let _ = (name, port);
            Ok(Self {})
        }
    }
}

/// Where a host that was found can be reached: the addresses of the Mac announcing `name`, at
/// the port it listens on. IPv4 first.
pub async fn resolve(name: &str, domain: &str) -> io::Result<Vec<SocketAddr>> {
    #[cfg(target_vendor = "apple")]
    {
        let (name, domain) = (name.to_string(), domain.to_string());
        let (target, port) = tokio::task::spawn_blocking(move || sys::resolve(&name, &domain, std::time::Duration::from_secs(5))).await.map_err(io::Error::other)??;
        let mut addresses: Vec<SocketAddr> = tokio::net::lookup_host((target.trim_end_matches('.'), port)).await?.collect();
        addresses.sort_by_key(|a| !a.is_ipv4());
        Ok(addresses)
    }
    #[cfg(not(target_vendor = "apple"))]
    {
        let _ = (name, domain);
        Err(io::Error::new(io::ErrorKind::Unsupported, "no Bonjour on this system"))
    }
}

#[cfg(target_vendor = "apple")]
mod sys {
    use std::collections::BTreeSet;
    use std::ffi::{CStr, CString, c_char, c_void};
    use std::io;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use super::DiscoveredHost;

    #[repr(C)]
    struct Opaque {
        _private: [u8; 0],
    }
    type DNSServiceRef = *mut Opaque;
    type Flags = u32;
    type ErrorCode = i32;

    const FLAG_MORE_COMING: Flags = 0x1;
    const FLAG_ADD: Flags = 0x2;

    type BrowseReply = unsafe extern "C" fn(DNSServiceRef, Flags, u32, ErrorCode, *const c_char, *const c_char, *const c_char, *mut c_void);
    type ResolveReply = unsafe extern "C" fn(DNSServiceRef, Flags, u32, ErrorCode, *const c_char, *const c_char, u16, u16, *const u8, *mut c_void);
    type RegisterReply = unsafe extern "C" fn(DNSServiceRef, Flags, ErrorCode, *const c_char, *const c_char, *const c_char, *mut c_void);

    unsafe extern "C" {
        fn DNSServiceBrowse(service: *mut DNSServiceRef, flags: Flags, interface: u32, regtype: *const c_char, domain: *const c_char, callback: BrowseReply, context: *mut c_void) -> ErrorCode;
        fn DNSServiceResolve(
            service: *mut DNSServiceRef,
            flags: Flags,
            interface: u32,
            name: *const c_char,
            regtype: *const c_char,
            domain: *const c_char,
            callback: ResolveReply,
            context: *mut c_void,
        ) -> ErrorCode;
        fn DNSServiceRegister(
            service: *mut DNSServiceRef,
            flags: Flags,
            interface: u32,
            name: *const c_char,
            regtype: *const c_char,
            domain: *const c_char,
            host: *const c_char,
            port: u16,
            txt_length: u16,
            txt: *const c_void,
            callback: Option<RegisterReply>,
            context: *mut c_void,
        ) -> ErrorCode;
        fn DNSServiceRefSockFD(service: DNSServiceRef) -> i32;
        fn DNSServiceProcessResult(service: DNSServiceRef) -> ErrorCode;
        fn DNSServiceRefDeallocate(service: DNSServiceRef);
    }

    fn failed(what: &str, code: ErrorCode) -> io::Error {
        io::Error::other(format!("{what} failed ({code})"))
    }

    fn regtype() -> CString {
        CString::new(remotemac_core::BONJOUR_TYPE).unwrap()
    }

    struct Handle(DNSServiceRef);
    // SAFETY: a DNSServiceRef may be used from any one thread at a time; it is only ever touched
    // by the thread it is moved to.
    unsafe impl Send for Handle {}

    /// Wait up to `timeout` for the service to have something to say, and let it say it.
    /// False if the connection to mDNSResponder is gone.
    fn process(service: DNSServiceRef, timeout: Duration) -> bool {
        // SAFETY: `service` is live for as long as its owner runs this.
        let fd = unsafe { DNSServiceRefSockFD(service) };
        let mut poll = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        // SAFETY: one valid pollfd.
        let ready = unsafe { libc::poll(&mut poll, 1, timeout.as_millis() as i32) };
        if ready > 0 {
            // SAFETY: as above; the callbacks this runs get the context their service was made with.
            return unsafe { DNSServiceProcessResult(service) } == 0;
        }
        true
    }

    /// A browse or a registration, kept going by a thread until it is dropped.
    pub struct Service {
        stop: Arc<AtomicBool>,
    }

    impl Drop for Service {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
        }
    }

    /// Runs `service` until told to stop, then frees it and `context` (a `Box<T>` made into a pointer).
    fn keep<T: 'static>(service: DNSServiceRef, context: *mut T, name: &str) -> Service {
        let stop = Arc::new(AtomicBool::new(false));
        let (theirs, handle, context) = (stop.clone(), Handle(service), context as usize);
        std::thread::Builder::new()
            .name(name.to_string())
            .spawn(move || {
                let handle = handle;
                while !theirs.load(Ordering::Acquire) && process(handle.0, Duration::from_millis(250)) {}
                // SAFETY: nothing else has the service, and once it is gone nothing calls back
                // into the context, which was a Box<T>.
                unsafe {
                    DNSServiceRefDeallocate(handle.0);
                    if context != 0 {
                        drop(Box::from_raw(context as *mut T));
                    }
                }
            })
            .expect("a thread for Bonjour");
        Service { stop }
    }

    struct Browsing {
        excluding: Option<String>,
        hosts: BTreeSet<DiscoveredHost>,
        on_change: Box<dyn Fn(Vec<DiscoveredHost>) + Send>,
    }

    unsafe extern "C" fn browse_reply(_: DNSServiceRef, flags: Flags, _interface: u32, error: ErrorCode, name: *const c_char, _regtype: *const c_char, domain: *const c_char, context: *mut c_void) {
        if error != 0 || name.is_null() || context.is_null() {
            return;
        }
        // SAFETY: the context is the Browsing this browse was started with, used only on its thread.
        let browsing = unsafe { &mut *(context as *mut Browsing) };
        // SAFETY: valid C strings for the length of the callback.
        let name = unsafe { CStr::from_ptr(name) }.to_string_lossy().into_owned();
        let domain = if domain.is_null() { String::new() } else { unsafe { CStr::from_ptr(domain) }.to_string_lossy().into_owned() };
        let host = DiscoveredHost { name, domain };
        if flags & FLAG_ADD != 0 {
            if browsing.excluding.as_deref() != Some(host.name.as_str()) {
                browsing.hosts.insert(host);
            }
        } else {
            browsing.hosts.remove(&host);
        }
        if flags & FLAG_MORE_COMING == 0 {
            let mut hosts: Vec<DiscoveredHost> = browsing.hosts.iter().cloned().collect();
            hosts.sort_by_key(|h| h.name.to_lowercase());
            // One Mac on Wi-Fi and Ethernet is found twice, under one name.
            hosts.dedup_by(|a, b| a.name == b.name);
            (browsing.on_change)(hosts);
        }
    }

    pub fn browse(excluding: Option<String>, on_change: Box<dyn Fn(Vec<DiscoveredHost>) + Send>) -> io::Result<Service> {
        let context = Box::into_raw(Box::new(Browsing { excluding, hosts: BTreeSet::new(), on_change }));
        let mut service: DNSServiceRef = std::ptr::null_mut();
        let regtype = regtype();
        // SAFETY: valid arguments; the context outlives the service (see `keep`).
        let code = unsafe { DNSServiceBrowse(&mut service, 0, 0, regtype.as_ptr(), std::ptr::null(), browse_reply, context.cast()) };
        if code != 0 || service.is_null() {
            // SAFETY: never handed to a service that lives.
            drop(unsafe { Box::from_raw(context) });
            return Err(failed("looking for hosts", code));
        }
        Ok(keep(service, context, "remotemac.browse"))
    }

    pub fn register(name: Option<&str>, port: u16) -> io::Result<Service> {
        let name = name.map(|n| CString::new(n.replace('\0', "")).unwrap());
        let mut service: DNSServiceRef = std::ptr::null_mut();
        let regtype = regtype();
        // SAFETY: valid arguments; no callback, so no context.
        let code = unsafe {
            DNSServiceRegister(
                &mut service,
                0,
                0,
                name.as_ref().map_or(std::ptr::null(), |n| n.as_ptr()),
                regtype.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                port.to_be(),
                0,
                std::ptr::null(),
                None,
                std::ptr::null_mut(),
            )
        };
        if code != 0 || service.is_null() {
            return Err(failed("announcing this Mac", code));
        }
        Ok(keep::<()>(service, std::ptr::null_mut(), "remotemac.advertise"))
    }

    type Resolved = Mutex<Option<Result<(String, u16), ErrorCode>>>;

    unsafe extern "C" fn resolve_reply(_: DNSServiceRef, _flags: Flags, _interface: u32, error: ErrorCode, _fullname: *const c_char, target: *const c_char, port: u16, _: u16, _: *const u8, context: *mut c_void) {
        if context.is_null() {
            return;
        }
        // SAFETY: the context is the slot `resolve` is waiting on, alive until it returns.
        let slot = unsafe { &*(context as *const Resolved) };
        let result = if error != 0 || target.is_null() {
            Err(error)
        } else {
            // SAFETY: a valid C string for the length of the callback.
            Ok((unsafe { CStr::from_ptr(target) }.to_string_lossy().into_owned(), u16::from_be(port)))
        };
        *slot.lock().unwrap() = Some(result);
    }

    /// The name of the Mac announcing `name`, and the port it listens on. Blocks for up to `timeout`.
    pub fn resolve(name: &str, domain: &str, timeout: Duration) -> io::Result<(String, u16)> {
        let invalid = |_| io::Error::new(io::ErrorKind::InvalidInput, "a name with a NUL in it");
        let name = CString::new(name).map_err(invalid)?;
        let domain = CString::new(if domain.is_empty() { "local." } else { domain }).map_err(invalid)?;
        let regtype = regtype();
        let slot: Resolved = Mutex::new(None);
        let mut service: DNSServiceRef = std::ptr::null_mut();
        // SAFETY: valid arguments; `slot` outlives the service, which is freed before returning.
        let code = unsafe { DNSServiceResolve(&mut service, 0, 0, name.as_ptr(), regtype.as_ptr(), domain.as_ptr(), resolve_reply, (&raw const slot) as *mut c_void) };
        if code != 0 || service.is_null() {
            return Err(failed("finding that host", code));
        }
        let deadline = Instant::now() + timeout;
        let mut alive = true;
        while alive && slot.lock().unwrap().is_none() && Instant::now() < deadline {
            alive = process(service, Duration::from_millis(100));
        }
        // SAFETY: made above, used nowhere else.
        unsafe { DNSServiceRefDeallocate(service) };
        match slot.into_inner().unwrap() {
            Some(Ok(found)) => Ok(found),
            Some(Err(code)) => Err(failed("finding that host", code)),
            None => Err(io::Error::new(io::ErrorKind::TimedOut, "that host is not on the network")),
        }
    }

}
