//! RemoteMac: see and control other Macs.
//!
//! - [`Host`] shares this Mac: its screen and sound go to one viewer at a time, which controls
//!   it, and whose camera and microphone its apps can use. It has more screens than one for
//!   those that ask: each screen beside its desktop goes to a viewer of its own.
//! - [`Viewer`] shows other Macs inside a window of the app that uses it: any number at once,
//!   as small live pictures or one of them large and under control.
//!
//! Both are macOS only. The parts that are not (the wire format, the media transport, finding
//! hosts) are in `remotemac-core` and `remotemac-net`, re-exported here as [`core`] and [`net`].

pub use remotemac_core as core;
pub use remotemac_net as net;

#[cfg(target_os = "macos")]
pub use remotemac_macos as macos;

#[cfg(target_os = "macos")]
pub mod host;

#[cfg(target_os = "macos")]
pub mod viewer;

#[cfg(target_os = "macos")]
pub use host::{Host, HostConfig, HostEvent, HostSessionStats, HostSource, InputCounts, StandInDevices};
#[cfg(target_os = "macos")]
pub use remotemac_macos::Rect;
#[cfg(target_os = "macos")]
pub use viewer::{Discovery, Event, Events, Mode, Reason, SessionId, State, Stats, SystemKeyMode, Target, Uplink, Viewer, ViewerSettings, discover};

pub use remotemac_core::AccessKey;
pub use remotemac_net::DiscoveredHost;
