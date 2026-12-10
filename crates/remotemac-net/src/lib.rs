//! RemoteMac over a network: the control channel (TCP), the media transport (UDP) and finding
//! hosts (Bonjour, through the system's mDNSResponder).
//!
//! Everything here runs on a small tokio runtime of the library's own ([`runtime`]), so that
//! callers need not be in one: the API is plain functions and callbacks.

pub mod control;
pub mod discovery;
pub mod media;
pub mod udp;

use std::sync::OnceLock;

pub use control::{CloseReason, ControlChannel, ControlReader, ControlSender, ControlWriter};
pub use discovery::{Advertiser, Browser, DiscoveredHost};
pub use media::MediaTransport;
pub use udp::UdpLink;

/// The runtime the network code runs on: started the first time it is asked for, and kept for
/// as long as the process lives.
pub fn runtime() -> &'static tokio::runtime::Handle {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RUNTIME
        .get_or_init(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_name("remotemac.net")
                .enable_all()
                .build()
                .expect("a runtime for RemoteMac's network code")
        })
        .handle()
}

/// Ask for a class of service on a socket's packets (macOS: the Wi-Fi access category they are
/// sent in). Elsewhere, nothing.
pub(crate) fn set_service_type(socket: &impl std::os::fd::AsRawFd, service: ServiceType) {
    #[cfg(target_vendor = "apple")]
    {
        const SO_NET_SERVICE_TYPE: libc::c_int = 0x1116;
        let value: libc::c_int = match service {
            ServiceType::InteractiveVideo => 3, // NET_SERVICE_TYPE_VI
            ServiceType::ResponsiveData => 8,   // NET_SERVICE_TYPE_RD
        };
        // SAFETY: a valid descriptor, and a value of the size the option takes.
        unsafe {
            libc::setsockopt(socket.as_raw_fd(), libc::SOL_SOCKET, SO_NET_SERVICE_TYPE, (&raw const value).cast(), size_of::<libc::c_int>() as libc::socklen_t);
        }
    }
    #[cfg(not(target_vendor = "apple"))]
    {
        let _ = (socket, service);
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum ServiceType {
    /// The stream: ahead of bulk traffic.
    InteractiveVideo,
    /// Input and the session's messages.
    ResponsiveData,
}
