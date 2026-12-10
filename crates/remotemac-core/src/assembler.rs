//! Putting video frames back together from datagrams, and deciding what to ask the sender for.

use std::collections::{BTreeMap, HashMap, VecDeque};

use crate::link::Datagram;
use crate::packet::{NackEntry, VideoPacketizer};

/// A complete video frame, as the sender's encoder made it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub id: u32,
    pub keyframe: bool,
    pub data: Vec<u8>,
}

#[derive(Debug, Default)]
pub struct AssemblerOutput {
    pub frames: Vec<Frame>,
    pub nacks: Vec<NackEntry>,
    pub need_keyframe: bool,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct AssemblerStats {
    pub packets_received: u32,
    pub duplicate_packets: u32,
    pub packets_nacked: u32,
    pub frames_delivered: u32,
    pub keyframe_requests: u32,
    pub frames_skipped: u32,
}

struct Partial {
    count: usize,
    keyframe: bool,
    parts: Vec<Option<Vec<u8>>>,
    received: usize,
    last_packet: f64,
    max_index: usize,
    nack_times: HashMap<u16, f64>,
}

impl Partial {
    fn new(count: usize, keyframe: bool, now: f64) -> Self {
        Self { count, keyframe, parts: vec![None; count], received: 0, last_packet: now, max_index: 0, nack_times: HashMap::new() }
    }

    fn complete(&self) -> bool {
        self.received == self.count
    }
}

/// Reassembles video frames from datagrams and decides what to ask the sender for.
///
/// Every frame except a keyframe depends on the one before it, so frames are released strictly
/// in order. Holes are repaired with NACKs (a LAN round trip is a few ms, far cheaper than a
/// keyframe); if a hole can't be repaired in time the assembler gives up, asks for a keyframe
/// and resynchronises on it.
///
/// Pure logic with the time passed in, so it can be tested without a network.
pub struct FrameAssembler {
    // Tunables (seconds).
    /// How long the tail of a frame may be outstanding with nothing newer arriving before it is NACKed.
    pub tail_delay: f64,
    /// A frame known only from the sender's heartbeat may still be in flight; wait this long before NACKing it.
    pub heartbeat_grace: f64,
    /// Holes this many fragments behind the newest fragment of a frame are treated as lost, not reordered.
    pub reorder_window: usize,
    pub min_nack_interval: f64,
    /// How long delivery may stay blocked on a hole before repairing stops and a keyframe is asked for.
    pub give_up_after: f64,
    pub keyframe_request_interval: f64,
    pub max_buffered_frames: u32,
    /// Latest round-trip estimate; widens the re-NACK interval on slow paths.
    pub rtt: f64,

    stats: AssemblerStats,
    partials: BTreeMap<u32, Partial>,
    /// Frames with no packets at all: when they were noticed, and when last asked for.
    missing: HashMap<u32, (f64, f64)>,
    highest_packet_frame: u32,
    next_deliver: u32,
    started: bool,
    waiting_for_keyframe: bool,
    highest_seen: u32,
    any_seen: bool,
    any_packet: bool,
    stall_since: Option<f64>,
    last_keyframe_request: f64,
}

impl Default for FrameAssembler {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameAssembler {
    pub fn new() -> Self {
        Self {
            tail_delay: 0.006,
            heartbeat_grace: 0.025,
            reorder_window: 8,
            min_nack_interval: 0.012,
            give_up_after: 0.30,
            keyframe_request_interval: 0.35,
            max_buffered_frames: 120,
            rtt: 0.004,
            stats: AssemblerStats::default(),
            partials: BTreeMap::new(),
            missing: HashMap::new(),
            highest_packet_frame: 0,
            next_deliver: 0,
            started: false,
            waiting_for_keyframe: true,
            highest_seen: 0,
            any_seen: false,
            any_packet: false,
            stall_since: None,
            last_keyframe_request: f64::NEG_INFINITY,
        }
    }

    pub fn stats(&self) -> AssemblerStats {
        self.stats
    }

    fn nack_interval(&self) -> f64 {
        self.min_nack_interval.max(self.rtt * 1.5)
    }

    /// Feed one video datagram: the whole plaintext, kind byte included.
    pub fn ingest(&mut self, packet: &[u8], now: f64) {
        if packet.len() < VideoPacketizer::HEADER_SIZE {
            return;
        }
        let keyframe = packet[1] & 1 != 0;
        let frame_id = u32::from_be_bytes(packet[2..6].try_into().unwrap());
        let index = u16::from_be_bytes(packet[6..8].try_into().unwrap()) as usize;
        let count = u16::from_be_bytes(packet[8..10].try_into().unwrap()) as usize;
        if count == 0 || index >= count {
            return;
        }
        self.stats.packets_received = self.stats.packets_received.wrapping_add(1);

        if self.started && !self.waiting_for_keyframe && frame_id < self.next_deliver {
            self.stats.duplicate_packets = self.stats.duplicate_packets.wrapping_add(1); // late retransmit of something already delivered
            return;
        }
        if !self.any_seen || frame_id > self.highest_seen {
            self.highest_seen = frame_id;
        }
        if !self.any_packet || frame_id > self.highest_packet_frame {
            self.highest_packet_frame = frame_id;
        }
        self.any_seen = true;
        self.any_packet = true;

        let partial = match self.partials.entry(frame_id) {
            std::collections::btree_map::Entry::Occupied(e) => {
                let p = e.into_mut();
                if p.count != count {
                    return;
                }
                p
            }
            std::collections::btree_map::Entry::Vacant(e) => {
                self.missing.remove(&frame_id);
                e.insert(Partial::new(count, keyframe, now))
            }
        };
        if partial.parts[index].is_none() {
            partial.parts[index] = Some(packet[VideoPacketizer::HEADER_SIZE..].to_vec());
            partial.received += 1;
        } else {
            self.stats.duplicate_packets = self.stats.duplicate_packets.wrapping_add(1);
        }
        partial.last_packet = now;
        if index > partial.max_index {
            partial.max_index = index;
        }
    }

    /// The sender periodically reports the newest frame it has sent, so a frame whose every
    /// packet was lost (with nothing after it, e.g. the screen went idle) is still noticed.
    pub fn note_sender_latest_frame(&mut self, frame_id: u32) {
        if !(self.started || self.any_seen) {
            // Nothing has arrived at all yet; make the first frame show up as missing.
            self.highest_seen = frame_id;
            self.any_seen = true;
            return;
        }
        if frame_id > self.highest_seen {
            self.highest_seen = frame_id;
        }
    }

    /// Forget everything and wait for the next keyframe (e.g. the decoder reported an error).
    pub fn resync(&mut self) {
        self.waiting_for_keyframe = true;
        self.stall_since = None;
        self.partials.retain(|_, p| p.keyframe);
        self.missing.clear();
    }

    /// Call after ingesting and on a timer (every few ms) to collect deliverable frames and requests.
    pub fn process(&mut self, now: f64) -> AssemblerOutput {
        let mut out = AssemblerOutput::default();

        // A complete keyframe ahead of the delivery point makes everything before it irrelevant.
        let mut newest_key: Option<u32> = None;
        for (&id, p) in &self.partials {
            if p.keyframe && p.complete() && (self.waiting_for_keyframe || !self.started || id > self.next_deliver) {
                newest_key = Some(newest_key.map_or(id, |k| k.max(id)));
            }
        }
        if let Some(key) = newest_key {
            let before = self.partials.len();
            self.partials.retain(|&id, _| id >= key);
            self.stats.frames_skipped = self.stats.frames_skipped.wrapping_add((before - self.partials.len()) as u32);
            self.missing.retain(|&id, _| id >= key);
            self.next_deliver = key;
            self.started = true;
            self.waiting_for_keyframe = false;
            self.stall_since = None;
        }

        if self.started && !self.waiting_for_keyframe {
            while self.partials.get(&self.next_deliver).is_some_and(Partial::complete) {
                let p = self.partials.remove(&self.next_deliver).unwrap();
                out.frames.push(Frame { id: self.next_deliver, keyframe: p.keyframe, data: assemble(p) });
                self.stats.frames_delivered = self.stats.frames_delivered.wrapping_add(1);
                self.next_deliver = self.next_deliver.wrapping_add(1);
                self.stall_since = None;
            }
        }

        if self.waiting_for_keyframe {
            // A keyframe that is still streaming in is the answer to our request (or the very
            // first frame); don't ask for another one on top of it.
            let key_in_flight = self.partials.values().any(|p| p.keyframe && !p.complete() && now - p.last_packet < 0.1);
            if self.any_seen && !key_in_flight && now - self.last_keyframe_request >= self.keyframe_request_interval {
                out.need_keyframe = true;
                self.last_keyframe_request = now;
                self.stats.keyframe_requests = self.stats.keyframe_requests.wrapping_add(1);
            }
            // A keyframe that is partly here is still worth repairing.
            let (interval, tail_delay, reorder_window, highest_seen) = (self.nack_interval(), self.tail_delay, self.reorder_window, self.highest_seen);
            for (&id, p) in self.partials.iter_mut() {
                if p.keyframe && !p.complete() {
                    request_missing(id, p, id < highest_seen, now, interval, tail_delay, reorder_window, &mut self.stats, &mut out);
                }
            }
            // Don't hoard delta frames we will never be able to decode.
            if self.partials.len() > self.max_buffered_frames as usize {
                self.partials.retain(|_, p| p.keyframe);
            }
            return out;
        }

        if !self.any_seen || self.highest_seen < self.next_deliver {
            return out;
        }

        // Delivery is blocked on `next_deliver`.
        let stall_since = *self.stall_since.get_or_insert(now);
        let span = self.highest_seen - self.next_deliver;
        if span > self.max_buffered_frames || now - stall_since > self.give_up_after {
            self.waiting_for_keyframe = true;
            self.stall_since = None;
            self.partials.retain(|_, p| p.keyframe);
            self.missing.clear();
            out.need_keyframe = true;
            self.last_keyframe_request = now;
            self.stats.keyframe_requests = self.stats.keyframe_requests.wrapping_add(1);
            return out;
        }

        let (interval, tail_delay, reorder_window) = (self.nack_interval(), self.tail_delay, self.reorder_window);
        let mut id = self.next_deliver;
        while id <= self.highest_seen {
            if let Some(p) = self.partials.get_mut(&id) {
                if !p.complete() {
                    request_missing(id, p, id < self.highest_seen, now, interval, tail_delay, reorder_window, &mut self.stats, &mut out);
                }
            } else {
                let (noticed, mut last_nack) = self.missing.get(&id).copied().unwrap_or((now, f64::NEG_INFINITY));
                // Packets from a newer frame prove this one was sent and lost. If it is only known
                // from the heartbeat it may simply not have landed yet.
                let proven = self.any_packet && id < self.highest_packet_frame;
                if (proven || now - noticed >= self.heartbeat_grace) && now - last_nack >= interval {
                    out.nacks.push(NackEntry { frame_id: id, indices: Vec::new() });
                    if last_nack == f64::NEG_INFINITY {
                        self.stats.packets_nacked = self.stats.packets_nacked.wrapping_add(1);
                    }
                    last_nack = now;
                }
                self.missing.insert(id, (noticed, last_nack));
            }
            if id == u32::MAX {
                break;
            }
            id += 1;
        }
        out
    }
}

#[allow(clippy::too_many_arguments)]
fn request_missing(
    id: u32,
    p: &mut Partial,
    later_arrived: bool,
    now: f64,
    interval: f64,
    tail_delay: f64,
    reorder_window: usize,
    stats: &mut AssemblerStats,
    out: &mut AssemblerOutput,
) {
    // Everything is fair game once newer frames are arriving or the frame has gone quiet.
    // While it is still streaming in, only holes well behind its newest fragment count.
    let limit = if later_arrived || now - p.last_packet >= tail_delay { p.count } else { p.max_index.saturating_sub(reorder_window) };
    if limit == 0 {
        return;
    }
    let mut indices = Vec::new();
    for i in 0..limit {
        if p.parts[i].is_some() {
            continue;
        }
        let key = i as u16;
        match p.nack_times.get(&key) {
            Some(&last) => {
                if now - last < interval {
                    continue;
                }
            }
            None => stats.packets_nacked = stats.packets_nacked.wrapping_add(1),
        }
        p.nack_times.insert(key, now);
        indices.push(key);
        if indices.len() == 200 {
            break; // keep the NACK in one datagram; the rest follows next round
        }
    }
    if !indices.is_empty() {
        out.nacks.push(NackEntry { frame_id: id, indices });
    }
}

fn assemble(mut p: Partial) -> Vec<u8> {
    if p.count == 1 {
        return p.parts[0].take().unwrap();
    }
    let total: usize = p.parts.iter().map(|part| part.as_ref().unwrap().len()).sum();
    let mut d = Vec::with_capacity(total);
    for part in &p.parts {
        d.extend_from_slice(part.as_ref().unwrap());
    }
    d
}

/// Recently sent video datagrams (already sealed), kept so NACKs can be answered.
pub(crate) struct RetransmitCache {
    frames: HashMap<u32, (f64, Vec<Datagram>)>,
    order: VecDeque<u32>,
    pub max_age: f64,
    pub max_frames: usize,
}

impl RetransmitCache {
    pub fn new() -> Self {
        Self { frames: HashMap::new(), order: VecDeque::new(), max_age: 1.5, max_frames: 400 }
    }

    pub fn store(&mut self, frame_id: u32, packets: Vec<Datagram>, now: f64) {
        self.frames.insert(frame_id, (now, packets));
        self.order.push_back(frame_id);
        while let Some(&first) = self.order.front() {
            let age = now - self.frames.get(&first).map_or(now, |f| f.0);
            if self.order.len() > self.max_frames || age > self.max_age {
                self.frames.remove(&first);
                self.order.pop_front();
            } else {
                break;
            }
        }
    }

    pub fn packets(&self, entry: &NackEntry) -> Vec<Datagram> {
        let Some((_, packets)) = self.frames.get(&entry.frame_id) else { return Vec::new() };
        if entry.indices.is_empty() {
            return packets.clone();
        }
        entry.indices.iter().filter_map(|&i| packets.get(i as usize).cloned()).collect()
    }
}
