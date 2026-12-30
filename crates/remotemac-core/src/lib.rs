//! What RemoteMac's two ends agree on, and the parts of each that need no operating system:
//! the wire format, the session's encryption, putting frames back together and asking for the
//! ones that were lost, deciding which frame goes up at which refresh, and the audio buffer.
//!
//! Everything here matches the Swift app (`Packages/RemoteMacKit`) byte for byte on the wire;
//! `tests/fixtures.rs` holds the two to it.

pub mod assembler;
pub mod audio;
pub mod bitrate;
pub mod bytes;
pub mod clock;
pub mod crypto;
pub mod display;
pub mod link;
pub mod log;
pub mod pacer;
pub mod packet;
pub mod stat;
pub mod transport;
pub mod wire;

pub use assembler::{AssemblerOutput, AssemblerStats, Frame, FrameAssembler};
pub use audio::{AudioJitterBuffer, AudioWire, JitterStats, PcmPacketizer, SampleFifo};
pub use bitrate::{BitrateController, DelayEstimator};
pub use bytes::{ByteReader, ByteWriter, Truncated};
pub use clock::Clock;
pub use crypto::{AccessKey, CryptoError, Handshake, Opener, PeerRole, Sealer, SessionKeys};
pub use display::MatchedDisplayShape;
pub use link::{Datagram, DatagramLink, ImpairedLink, Impairment, LoopbackImpairment, LoopbackLink};
pub use pacer::{FramePacer, PacerSettings, PacerStats, Shown};
pub use packet::{NackEntry, PacketKind, VideoPacketizer};
pub use stat::RollingStat;
pub use transport::{MediaCore, MediaEvent, MediaStats};
pub use wire::{
    ControlMessage, CursorShape, Hello, HostReport, InputEvent, ReceiverReport, RemoteDisplayChoice, ScreensAsk,
    StreamInfo, VideoCodec, VideoRequest, Welcome, WireError,
};

/// The service hosts announce themselves as, and the port they listen on (TCP and UDP).
pub const BONJOUR_TYPE: &str = "_remotemac._tcp";
pub const DEFAULT_PORT: u16 = 47823;
