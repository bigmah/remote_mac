//! RemoteMac's macOS parts, each a thing of its own with a plain Rust face: screen capture,
//! the VideoToolbox encoder and decoder, input injection, the display made to fit a viewer, the
//! camera and microphone that apps on the host see, and what a viewer draws with.
//!
//! Nothing here knows about sessions or the network: `remotemac` puts these together.
#![cfg(target_os = "macos")]

pub mod camera;
pub mod capture;
pub mod clipboard;
pub mod codec;
pub mod cursor;
pub mod display;
pub mod input;
pub mod mic;
pub mod presenter;
pub mod system;
pub mod uplink;
pub mod util;
pub mod view;

pub use util::{PixelBuffer, Rect, Worker};
