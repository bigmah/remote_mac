//! The real-time media flow between host and viewer, as a machine with no clock and no socket of
//! its own: datagrams and the time go in, datagrams and events come out. `remotemac-net` drives
//! one over UDP; the tests drive two against each other over a network they make up.

use std::collections::VecDeque;

use crate::assembler::{AssemblerStats, Frame, FrameAssembler, RetransmitCache};
use crate::bytes::{ByteReader, ByteWriter};
use crate::crypto::{Opener, Sealer, SessionKeys};
use crate::link::Datagram;
use crate::packet::{NackEntry, PacketKind, VideoPacketizer};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct MediaStats {
    pub bytes_sent: u64,
    pub bytes_received: u64,
    pub video_frames_sent: u32,
    pub retransmitted_packets: u32,
    pub audio_packets_received: u32,
    pub undecryptable: u32,
    pub receive: AssemblerStats,
}

/// What arrived.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaEvent {
    /// A complete, in-order video frame.
    VideoFrame(Frame),
    /// One audio packet: its sequence number, the timestamp of its first frame (in sample
    /// frames), and its PCM payload.
    Audio { seq: u32, timestamp: u32, payload: Datagram },
    /// The incoming video stream can't be repaired; ask the peer for a keyframe.
    NeedKeyframe,
    /// A datagram kind this transport doesn't own (hello / helloAck), for binding the session.
    SessionPacket { kind: u8, payload: Datagram },
}

/// How often [`MediaCore::tick`] is to be called (seconds), and [`MediaCore::pace`] while
/// [`MediaCore::is_pacing`].
pub const TICK_INTERVAL: f64 = 0.004;
pub const PACE_INTERVAL: f64 = 0.001;

struct Pending {
    frame_id: u32,
    datagrams: Vec<Datagram>,
    next: usize,
}

/// Encrypted datagrams carrying video frames (with NACK-based repair), audio packets and
/// clock-sync pings.
///
/// Symmetric: each side can send one video stream and one audio stream and receive one of each.
/// The host sends screen + system audio and receives camera + microphone.
///
/// Whatever a call produces is collected inside: take the datagrams to send with
/// [`take_outgoing`](Self::take_outgoing) and what arrived with [`take_events`](Self::take_events)
/// after each call.
pub struct MediaCore {
    sealer: Sealer,
    opener: Opener,
    assembler: FrameAssembler,
    cache: RetransmitCache,
    pending: VecDeque<Pending>,
    next_frame_id: u32,
    latest_sent_frame: Option<u32>,
    audio_seq: u32,
    ticks: u64,
    ping_id: u32,
    /// (round trip in seconds, clock offset in µs)
    rtt_samples: VecDeque<(f64, i64)>,
    stats: MediaStats,
    rtt: f64,
    clock_offset: i64,
    last_receive: f64,
    outgoing: Vec<Datagram>,
    events: Vec<MediaEvent>,
    /// Packets per 1 ms pacing slot when a frame is too big to send in one burst (64 ≈ 600 Mbit/s).
    pub burst_packets: usize,
    pub max_payload: usize,
}

impl MediaCore {
    pub fn new(keys: &SessionKeys, now: f64) -> Self {
        Self {
            sealer: Sealer::new(&keys.send, 1),
            opener: Opener::new(&keys.receive, 1, false),
            assembler: FrameAssembler::new(),
            cache: RetransmitCache::new(),
            pending: VecDeque::new(),
            next_frame_id: 0,
            latest_sent_frame: None,
            audio_seq: 0,
            ticks: 0,
            ping_id: 0,
            rtt_samples: VecDeque::new(),
            stats: MediaStats::default(),
            rtt: 0.0,
            clock_offset: 0,
            last_receive: now,
            outgoing: Vec::new(),
            events: Vec::new(),
            burst_packets: 64,
            max_payload: VideoPacketizer::DEFAULT_MAX_PAYLOAD,
        }
    }

    // ------------------------------------------------------------ what comes out

    /// The datagrams to put on the wire, in order.
    pub fn take_outgoing(&mut self) -> Vec<Datagram> {
        std::mem::take(&mut self.outgoing)
    }

    pub fn has_outgoing(&self) -> bool {
        !self.outgoing.is_empty()
    }

    pub fn take_events(&mut self) -> Vec<MediaEvent> {
        std::mem::take(&mut self.events)
    }

    /// A frame too big for one burst is still going out: call [`pace`](Self::pace) every millisecond.
    pub fn is_pacing(&self) -> bool {
        !self.pending.is_empty()
    }

    pub fn stats(&self) -> MediaStats {
        self.stats
    }

    /// Smoothed round-trip time in seconds (0 until the first pong).
    pub fn rtt(&self) -> f64 {
        self.rtt
    }

    /// Add to a local clock reading in microseconds to get the peer's clock.
    pub fn remote_clock_offset_micros(&self) -> i64 {
        self.clock_offset
    }

    /// When anything valid last arrived from the peer.
    pub fn last_receive(&self) -> f64 {
        self.last_receive
    }

    pub fn assembler(&mut self) -> &mut FrameAssembler {
        &mut self.assembler
    }

    // ------------------------------------------------------------ sending

    fn transmit(&mut self, datagram: Datagram) {
        self.stats.bytes_sent = self.stats.bytes_sent.wrapping_add(datagram.len() as u64);
        self.outgoing.push(datagram);
    }

    /// Send one encoded frame. Frames are numbered in call order.
    pub fn send_video_frame(&mut self, frame: &[u8], keyframe: bool, now: f64) {
        let id = self.next_frame_id;
        self.next_frame_id = self.next_frame_id.wrapping_add(1);
        let count = frame.len().div_ceil(self.max_payload).max(1);
        assert!(count <= u16::MAX as usize, "frame too large to packetize");
        let mut sealed: Vec<Datagram> = Vec::with_capacity(count);
        for i in 0..count {
            let start = i * self.max_payload;
            let end = frame.len().min(start + self.max_payload);
            let mut header = [0u8; VideoPacketizer::HEADER_SIZE];
            header[0] = PacketKind::Video as u8;
            header[1] = keyframe as u8;
            header[2..6].copy_from_slice(&id.to_be_bytes());
            header[6..8].copy_from_slice(&(i as u16).to_be_bytes());
            header[8..10].copy_from_slice(&(count as u16).to_be_bytes());
            sealed.push(self.sealer.seal_parts(&[&header, &frame[start..end]]).into());
        }
        self.cache.store(id, sealed.clone(), now);
        self.stats.video_frames_sent = self.stats.video_frames_sent.wrapping_add(1);
        if self.pending.is_empty() && sealed.len() <= self.burst_packets {
            for d in sealed {
                self.transmit(d);
            }
            self.latest_sent_frame = Some(id);
        } else {
            // Spread big frames over a few milliseconds so they don't overrun Wi-Fi queues.
            self.pending.push_back(Pending { frame_id: id, datagrams: sealed, next: 0 });
        }
    }

    /// One millisecond's worth of whatever is waiting to go out.
    pub fn pace(&mut self) {
        // If the backlog is growing, drain faster rather than adding latency: aim to clear it in ~6 slots.
        let backlog: usize = self.pending.iter().map(|p| p.datagrams.len() - p.next).sum();
        let mut budget = self.burst_packets.max(backlog / 6);
        while budget > 0 {
            let Some(front) = self.pending.front_mut() else { break };
            let take = budget.min(front.datagrams.len() - front.next);
            let batch: Vec<Datagram> = front.datagrams[front.next..front.next + take].to_vec();
            front.next += take;
            budget -= take;
            let finished = (front.next == front.datagrams.len()).then_some(front.frame_id);
            for d in batch {
                self.transmit(d);
            }
            if let Some(id) = finished {
                self.latest_sent_frame = Some(id);
                self.pending.pop_front();
            }
        }
    }

    /// Send one audio packet (already encoded PCM). `timestamp` is the sample-frame index of its first frame.
    pub fn send_audio(&mut self, payload: &[u8], timestamp: u32) {
        let mut header = [0u8; 10];
        header[0] = PacketKind::Audio as u8;
        header[2..6].copy_from_slice(&self.audio_seq.to_be_bytes());
        header[6..10].copy_from_slice(&timestamp.to_be_bytes());
        self.audio_seq = self.audio_seq.wrapping_add(1);
        let sealed = self.sealer.seal_parts(&[&header, payload]);
        self.transmit(sealed.into());
    }

    /// Send a small session datagram (hello / helloAck) through the same encrypted flow.
    pub fn send_session_packet(&mut self, kind: u8, payload: &[u8]) {
        let sealed = self.sealer.seal_parts(&[&[kind], payload]);
        self.transmit(sealed.into());
    }

    // ------------------------------------------------------------ receiving

    /// One datagram off the wire. `now` in seconds and `now_micros` are the same moment on the
    /// local clock.
    pub fn receive(&mut self, datagram: &[u8], now: f64, now_micros: u64) {
        let plain = match self.opener.open(datagram) {
            Ok(plain) if !plain.is_empty() => Datagram::from(plain),
            _ => {
                self.stats.undecryptable = self.stats.undecryptable.wrapping_add(1);
                return;
            }
        };
        self.stats.bytes_received = self.stats.bytes_received.wrapping_add(datagram.len() as u64);
        self.last_receive = now;
        let Some(kind) = PacketKind::from_raw(plain[0]) else { return };
        match kind {
            PacketKind::Video => {
                self.assembler.ingest(&plain, now);
                self.drain_assembler(now);
            }
            PacketKind::Audio => {
                if plain.len() < 10 {
                    return;
                }
                let seq = u32::from_be_bytes(plain[2..6].try_into().unwrap());
                let timestamp = u32::from_be_bytes(plain[6..10].try_into().unwrap());
                self.stats.audio_packets_received = self.stats.audio_packets_received.wrapping_add(1);
                self.events.push(MediaEvent::Audio { seq, timestamp, payload: plain.slice(10..) });
            }
            PacketKind::Nack => self.handle_nack(&plain),
            PacketKind::Ping => self.handle_ping(&plain, now_micros),
            PacketKind::Pong => self.handle_pong(&plain, now_micros),
            PacketKind::Hello | PacketKind::HelloAck => {
                self.events.push(MediaEvent::SessionPacket { kind: plain[0], payload: plain.slice(1..) });
            }
        }
    }

    fn drain_assembler(&mut self, now: f64) {
        let out = self.assembler.process(now);
        if !out.nacks.is_empty() {
            self.send_nacks(&out.nacks);
        }
        if out.need_keyframe {
            self.events.push(MediaEvent::NeedKeyframe);
        }
        let changed = !out.frames.is_empty() || !out.nacks.is_empty() || out.need_keyframe;
        for frame in out.frames {
            self.events.push(MediaEvent::VideoFrame(frame));
        }
        if changed {
            self.stats.receive = self.assembler.stats();
        }
    }

    /// Drop what has arrived of the incoming video and wait for a keyframe (the decoder lost sync).
    pub fn resync_incoming_video(&mut self) {
        self.assembler.resync();
    }

    fn send_nacks(&mut self, entries: &[NackEntry]) {
        let mut current: Vec<u8> = vec![PacketKind::Nack as u8, 0];
        let mut count: u8 = 0;
        for e in entries {
            let size = 5 + e.indices.len() * 2;
            if current.len() + size > self.max_payload || count == 255 {
                self.flush_nack(&mut current, &mut count);
            }
            current.extend_from_slice(&e.frame_id.to_be_bytes());
            current.push(e.indices.len() as u8);
            for i in &e.indices {
                current.extend_from_slice(&i.to_be_bytes());
            }
            count += 1;
        }
        self.flush_nack(&mut current, &mut count);
    }

    fn flush_nack(&mut self, current: &mut Vec<u8>, count: &mut u8) {
        if *count == 0 {
            return;
        }
        current[1] = *count;
        let sealed = self.sealer.seal(current);
        self.transmit(sealed.into());
        current.truncate(2);
        *count = 0;
    }

    fn handle_nack(&mut self, plain: &[u8]) {
        let mut r = ByteReader::new(plain);
        let (Ok(_), Ok(n)) = (r.u8(), r.u8()) else { return };
        let mut resend: Vec<Datagram> = Vec::new();
        'entries: for _ in 0..n {
            let (Ok(frame_id), Ok(c)) = (r.u32(), r.u8()) else { break };
            let mut indices = Vec::with_capacity(c as usize);
            for _ in 0..c {
                let Ok(i) = r.u16() else {
                    resend.extend(self.cache.packets(&NackEntry { frame_id, indices }));
                    break 'entries;
                };
                indices.push(i);
            }
            resend.extend(self.cache.packets(&NackEntry { frame_id, indices }));
        }
        if resend.is_empty() {
            return;
        }
        self.stats.retransmitted_packets = self.stats.retransmitted_packets.wrapping_add(resend.len() as u32);
        // Repairs go out at once, ahead of anything being paced.
        for d in resend {
            self.transmit(d);
        }
    }

    // ------------------------------------------------------------ timers, ping

    /// Every four milliseconds: collects what the assembler has decided since, and pings.
    pub fn tick(&mut self, now: f64, now_micros: u64) {
        self.ticks = self.ticks.wrapping_add(1);
        self.drain_assembler(now);
        // Ping fast at first so RTT / clock offset settle quickly, then 5 Hz.
        let interval = if self.ticks < 250 { 12 } else { 50 };
        if self.ticks.is_multiple_of(interval) {
            self.send_ping(now_micros);
        }
    }

    fn send_ping(&mut self, now_micros: u64) {
        self.ping_id = self.ping_id.wrapping_add(1);
        let mut w = ByteWriter::with_capacity(20);
        w.u8(PacketKind::Ping as u8);
        w.u32(self.ping_id);
        w.u64(now_micros);
        w.bool(self.latest_sent_frame.is_some());
        w.u32(self.latest_sent_frame.unwrap_or(0));
        let sealed = self.sealer.seal(&w.data);
        self.transmit(sealed.into());
    }

    fn handle_ping(&mut self, plain: &[u8], now_micros: u64) {
        let mut r = ByteReader::new(plain);
        let (Ok(_), Ok(id), Ok(sent), Ok(has_video), Ok(latest)) = (r.u8(), r.u32(), r.u64(), r.bool(), r.u32()) else { return };
        if has_video {
            self.assembler.note_sender_latest_frame(latest);
        }
        let mut w = ByteWriter::with_capacity(24);
        w.u8(PacketKind::Pong as u8);
        w.u32(id);
        w.u64(sent);
        w.u64(now_micros);
        let sealed = self.sealer.seal(&w.data);
        self.transmit(sealed.into());
    }

    fn handle_pong(&mut self, plain: &[u8], now_micros: u64) {
        let mut r = ByteReader::new(plain);
        let (Ok(_), Ok(_), Ok(sent), Ok(remote)) = (r.u8(), r.u32(), r.u64(), r.u64()) else { return };
        if now_micros < sent {
            return;
        }
        let rtt = (now_micros - sent) as f64 / 1e6;
        let offset = (remote as i64).wrapping_sub(sent as i64).wrapping_sub(((now_micros - sent) / 2) as i64);
        self.rtt_samples.push_back((rtt, offset));
        if self.rtt_samples.len() > 40 {
            self.rtt_samples.pop_front();
        }
        // The sample with the least delay has the least queueing noise in its offset estimate.
        let best = self.rtt_samples.iter().copied().min_by(|a, b| a.0.total_cmp(&b.0)).unwrap();
        self.assembler.rtt = best.0;
        self.rtt = if self.rtt == 0.0 { rtt } else { self.rtt * 0.85 + rtt * 0.15 };
        self.clock_offset = best.1;
    }
}
