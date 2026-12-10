//! The datagrams of the media flow (UDP), as they are before sealing.

/// Datagram kinds on the media flow: the first byte of every decrypted datagram.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum PacketKind {
    Video = 1,
    Audio = 2,
    Nack = 3,
    Ping = 4,
    Pong = 5,
    Hello = 6,
    HelloAck = 7,
}

impl PacketKind {
    pub fn from_raw(v: u8) -> Option<Self> {
        Some(match v {
            1 => PacketKind::Video,
            2 => PacketKind::Audio,
            3 => PacketKind::Nack,
            4 => PacketKind::Ping,
            5 => PacketKind::Pong,
            6 => PacketKind::Hello,
            7 => PacketKind::HelloAck,
            _ => return None,
        })
    }
}

/// Splits one encoded frame into MTU-sized datagrams.
/// Header: `[kind][flags][frameID u32][index u16][count u16]`
pub struct VideoPacketizer;

impl VideoPacketizer {
    pub const HEADER_SIZE: usize = 10;
    /// Keeps a sealed datagram under 1232 bytes, the IPv6 minimum-MTU payload, so the stream
    /// never fragments on Wi-Fi, Ethernet or a WireGuard/Tailscale tunnel.
    pub const DEFAULT_MAX_PAYLOAD: usize = 1160;

    pub fn packetize(frame: &[u8], frame_id: u32, keyframe: bool, max_payload: usize) -> Vec<Vec<u8>> {
        let count = frame.len().div_ceil(max_payload).max(1);
        assert!(count <= u16::MAX as usize, "frame too large to packetize");
        let mut out = Vec::with_capacity(count);
        for i in 0..count {
            let start = i * max_payload;
            let len = max_payload.min(frame.len() - start);
            let mut d = Vec::with_capacity(Self::HEADER_SIZE + len);
            d.push(PacketKind::Video as u8);
            d.push(keyframe as u8);
            d.extend_from_slice(&frame_id.to_be_bytes());
            d.extend_from_slice(&(i as u16).to_be_bytes());
            d.extend_from_slice(&(count as u16).to_be_bytes());
            d.extend_from_slice(&frame[start..start + len]);
            out.push(d);
        }
        out
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NackEntry {
    pub frame_id: u32,
    /// Missing fragment indices. Empty means "send the whole frame again" (nothing of it arrived).
    pub indices: Vec<u16>,
}
