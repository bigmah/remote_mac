//! Sound: the buffer between the network and the audio device, and the cutting of captured
//! sound into packets.

use std::cell::UnsafeCell;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

pub struct AudioWire;

impl AudioWire {
    pub const SAMPLE_RATE: f64 = 48_000.0;
    /// 5 ms packets: small enough to fit one datagram in stereo and to keep latency low.
    pub const FRAMES_PER_PACKET: usize = 240;
}

#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct JitterStats {
    pub underruns: usize,
    pub overflows: usize,
    pub lost_packets: usize,
    pub buffered_ms: f64,
    pub target_ms: f64,
}

/// Sound this far above the target (seconds) is more than the link's unevenness accounts for:
/// it is what a stall left behind, and is played off instead of kept as delay.
const CATCH_UP_ABOVE: f64 = 0.012;
/// How much faster than it was recorded sound is played while catching up, at most: 3%, a
/// quarter-tone for the second or two it lasts.
const CATCH_UP_RATE: f64 = 0.03;
/// Quieter than this (about −50 dB) is a pause, which can be passed over with nobody the
/// wiser: the cheapest way there is to get rid of delay.
const QUIET: f32 = 0.003;
/// A pause is only passed over if it lasts this long (seconds): a loud sound crossing zero
/// is quiet for a sample or two as well.
const QUIET_RUN: f64 = 0.002;
/// How far back the buffer looks when it settles how much to hold: this many parts of this
/// many seconds each (the part now filling and the ones before it, so ten to twelve seconds).
/// What the link did in that time is what it is taken to be like.
const MEMORY_PARTS: usize = 6;
const MEMORY_PART: f64 = 2.0;
/// Held over what the deepest dip in that time needed (seconds).
const MARGIN: f64 = 0.003;
/// A raise of no more than this (seconds) is made the first time the buffer runs dry: it costs
/// little. A larger one waits for the buffer to run dry again within the time looked back
/// over: one stall is not worth holding everything back for, and stalls that keep coming are.
const CHEAP_RAISE: f64 = 0.015;
/// The target only comes down for more than this (seconds).
const STEADY: f64 = 0.002;

/// What only the pulling side touches.
struct Consumer {
    frac: f64,
    buffering: bool,
    smoothed_fill: f64,
    /// The fill averaged over a twentieth of a second or so: what a stall left shows in it at
    /// once, the two-at-a-time arrival of packets hardly at all.
    quick_fill: f64,
    /// It ran dry, and nothing has arrived since: how many frames of silence that has been.
    starving: Option<usize>,
    /// What the target was when it ran dry.
    ran_dry_at: usize,
    /// How far below the target the buffer has got (frames) since sound last arrived: a dip
    /// that is not over yet, and may still end with the buffer dry.
    dipping: usize,
    /// In each part of the time looked back over: how far below the target the buffer got and
    /// came back from (frames), which is about how long the link's longest stall in it lasted...
    dips: [usize; MEMORY_PARTS],
    /// ...how many times it ran dry...
    dry: [u8; MEMORY_PARTS],
    /// ...and how much would have seen it through the longest stall it ran dry in, where
    /// nothing has been done about that: one stall is not held for until there is another.
    stalls: [usize; MEMORY_PARTS],
    /// The part now filling, and how many frames of it have gone by.
    part: usize,
    part_frames: usize,
    /// The last "start buffering again" from the pushing side that was acted on.
    generation: u32,
}

/// Network → audio-device elastic buffer.
///
/// Packets arrive on a network thread with jitter and on the *sender's* sample clock; the audio
/// device pulls on its own real-time thread and clock. The buffer holds a small target amount of
/// audio and nudges its playback rate by a fraction of a percent to cancel clock drift, so it
/// neither grows (latency) nor runs dry (glitches).
///
/// Samples are interleaved `f32`. [`pull`](Self::pull) takes no lock and allocates nothing: it is
/// safe on a real-time thread. The two sides share only atomics: where each has got to, and what
/// the pushing side has told the pulling side to pass over.
pub struct AudioJitterBuffer {
    pub channels: usize,
    pub sample_rate: f64,
    /// Frames.
    capacity: usize,
    /// `f32` bits. Every access is a single relaxed load or store: an ordinary move.
    storage: Box<[AtomicU32]>,
    /// Frames ever written (the pushing side's).
    write: AtomicU64,
    /// Frames ever read (the pulling side's).
    read: AtomicU64,
    /// Nothing before this is to be played: how the pushing side discards (the consumer stopped
    /// pulling, a long gap in the stream, a reset).
    skip_to: AtomicU64,
    /// Bumped by the pushing side when playback should wait for the buffer to fill again.
    rebuffer: AtomicU32,
    target: AtomicUsize,
    min_target: usize,
    max_target: usize,
    underruns: AtomicUsize,
    overflows: AtomicUsize,
    lost_packets: AtomicUsize,
    /// The pushing side's own state. Never taken by `pull`.
    producer: Mutex<Option<u32>>,
    consumer: UnsafeCell<Consumer>,
    pulling: AtomicBool,
}

// SAFETY: `consumer` is only reached through `pull`, which lets one thread in at a time (`pulling`).
unsafe impl Sync for AudioJitterBuffer {}

impl AudioJitterBuffer {
    /// `target_ms`: steady-state latency to hold. Grows automatically if the link is jittery.
    pub fn new(channels: usize, target_ms: f64) -> Self {
        Self::with(channels, AudioWire::SAMPLE_RATE, target_ms, 160.0)
    }

    pub fn with(channels: usize, sample_rate: f64, target_ms: f64, max_target_ms: f64) -> Self {
        let capacity = sample_rate as usize; // one second
        let min_target = (target_ms / 1000.0 * sample_rate) as usize;
        let max_target = (max_target_ms / 1000.0 * sample_rate) as usize;
        Self {
            channels,
            sample_rate,
            capacity,
            storage: (0..capacity * channels).map(|_| AtomicU32::new(0)).collect(),
            write: AtomicU64::new(0),
            read: AtomicU64::new(0),
            skip_to: AtomicU64::new(0),
            rebuffer: AtomicU32::new(0),
            target: AtomicUsize::new(min_target),
            min_target,
            max_target,
            underruns: AtomicUsize::new(0),
            overflows: AtomicUsize::new(0),
            lost_packets: AtomicUsize::new(0),
            producer: Mutex::new(None),
            consumer: UnsafeCell::new(Consumer {
                frac: 0.0,
                buffering: true,
                smoothed_fill: min_target as f64,
                quick_fill: min_target as f64,
                starving: None,
                ran_dry_at: min_target,
                dipping: 0,
                dips: [0; MEMORY_PARTS],
                dry: [0; MEMORY_PARTS],
                stalls: [0; MEMORY_PARTS],
                part: 0,
                part_frames: 0,
                generation: 0,
            }),
            pulling: AtomicBool::new(false),
        }
    }

    /// Frames waiting to be played, as either side may reckon it.
    fn fill(&self) -> usize {
        let start = self.skip_to.load(Ordering::Acquire).max(self.read.load(Ordering::Acquire));
        self.write.load(Ordering::Acquire).saturating_sub(start) as usize
    }

    pub fn stats(&self) -> JitterStats {
        JitterStats {
            underruns: self.underruns.load(Ordering::Relaxed),
            overflows: self.overflows.load(Ordering::Relaxed),
            lost_packets: self.lost_packets.load(Ordering::Relaxed),
            buffered_ms: self.fill() as f64 / self.sample_rate * 1000.0,
            target_ms: self.target.load(Ordering::Relaxed) as f64 / self.sample_rate * 1000.0,
        }
    }

    /// Drop what is waiting and start again with whatever comes next.
    pub fn reset(&self) {
        let mut expected = self.producer.lock().unwrap();
        *expected = None;
        self.discard_all();
    }

    /// Nothing written so far is to be played, and playback waits for the buffer to fill again.
    fn discard_all(&self) {
        self.skip_to.fetch_max(self.write.load(Ordering::Acquire), Ordering::AcqRel);
        self.rebuffer.fetch_add(1, Ordering::AcqRel);
    }

    /// Push one packet of interleaved Int16 little-endian PCM.
    pub fn push_i16(&self, seq: u32, data: &[u8]) {
        let frames = data.len() / (2 * self.channels);
        if frames == 0 {
            return;
        }
        let mut expected = self.producer.lock().unwrap();
        if !self.admit(&mut expected, seq, frames) {
            return;
        }
        const SCALE: f32 = 1.0 / 32768.0;
        let samples = data.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]]) as f32 * SCALE);
        self.write_frames(samples, frames);
    }

    /// Push interleaved `f32` frames directly (same-process use and tests).
    pub fn push_f32(&self, seq: u32, samples: &[f32]) {
        let frames = samples.len() / self.channels;
        if frames == 0 {
            return;
        }
        let mut expected = self.producer.lock().unwrap();
        if !self.admit(&mut expected, seq, frames) {
            return;
        }
        self.write_frames(samples.iter().copied(), frames);
    }

    fn write_frames(&self, mut samples: impl Iterator<Item = f32>, frames: usize) {
        let start = self.write.load(Ordering::Relaxed);
        let mut w = (start % self.capacity as u64) as usize;
        for _ in 0..frames {
            let base = w * self.channels;
            for c in 0..self.channels {
                self.storage[base + c].store(samples.next().unwrap_or(0.0).to_bits(), Ordering::Relaxed);
            }
            w += 1;
            if w == self.capacity {
                w = 0;
            }
        }
        self.write.store(start + frames as u64, Ordering::Release);
    }

    /// Sequence bookkeeping and overflow protection. Called with the pushing side's lock held.
    fn admit(&self, expected: &mut Option<u32>, seq: u32, frames: usize) -> bool {
        // More than the buffer can ever hold at once is nothing a sender here produces.
        if frames > self.capacity - self.max_target.min(self.capacity / 2) {
            return false;
        }
        if let Some(e) = *expected {
            let delta = seq.wrapping_sub(e) as i32;
            if delta < 0 {
                return false; // late or duplicate
            }
            if delta > 0 {
                self.lost_packets.fetch_add(delta as usize, Ordering::Relaxed);
                // Keep the timeline intact for small gaps by inserting silence; resync on big ones.
                if delta <= 4 {
                    let silence = (delta as usize * frames).min(self.capacity - self.fill().min(self.capacity));
                    self.write_frames(std::iter::repeat(0.0), silence);
                } else {
                    self.discard_all();
                }
            }
        }
        *expected = Some(seq.wrapping_add(1));
        let fill = self.fill();
        if fill + frames > self.capacity {
            // The consumer stopped pulling; keep only the newest target's worth.
            let keep = self.target.load(Ordering::Relaxed).min(fill);
            self.skip_to.fetch_max(self.write.load(Ordering::Relaxed) - keep as u64, Ordering::AcqRel);
            self.overflows.fetch_add(1, Ordering::Relaxed);
        }
        true
    }

    #[inline]
    fn sample(&self, frame: usize, channel: usize) -> f32 {
        f32::from_bits(self.storage[frame * self.channels + channel].load(Ordering::Relaxed))
    }

    /// Fill `out` with `out.len() / channels` interleaved frames. Outputs silence while (re)buffering.
    ///
    /// For one thread at a time (the audio device's); a second caller at the same moment gets silence.
    pub fn pull(&self, out: &mut [f32]) {
        if self.pulling.swap(true, Ordering::Acquire) {
            out.fill(0.0);
            return;
        }
        // SAFETY: `pulling` was false and is now true: nobody else is in here.
        let state = unsafe { &mut *self.consumer.get() };
        self.pull_locked(state, out);
        self.pulling.store(false, Ordering::Release);
    }

    fn pull_locked(&self, s: &mut Consumer, out: &mut [f32]) {
        let channels = self.channels;
        let frames = out.len() / channels;
        let total = frames * channels;
        let capacity = self.capacity;
        let rate = self.sample_rate;
        let mut target = self.target.load(Ordering::Relaxed);

        // What the pushing side has said since last time. (In this order: what is to be skipped
        // was written before it was said to be.)
        let generation = self.rebuffer.load(Ordering::Acquire);
        let skip = self.skip_to.load(Ordering::Acquire);
        let written = self.write.load(Ordering::Acquire);
        let mut read = self.read.load(Ordering::Relaxed);
        if skip > read {
            read = skip.min(written);
        }
        if generation != s.generation {
            s.generation = generation;
            s.buffering = true;
            // Told to wait, which is no stall of the link's.
            s.starving = None;
        }
        let mut fill = (written - read) as usize;
        target = self.look_back(s, frames, target);

        if s.buffering {
            // How long a stall lasted is known when the first sound after it arrives.
            if let Some(starved) = s.starving {
                if fill == 0 {
                    s.starving = Some(starved.saturating_add(frames));
                } else {
                    s.starving = None;
                    target = self.ran_dry(s, s.ran_dry_at.saturating_add(starved), frames, target);
                }
            }
            if fill >= target {
                s.buffering = false;
                s.smoothed_fill = fill as f64;
                s.quick_fill = fill as f64;
                s.frac = 0.0;
            } else {
                out[..total].fill(0.0);
                self.read.store(read, Ordering::Release);
                return;
            }
        }

        // Far too much buffered (the device stalled, or a burst arrived): jump back to target.
        if fill > target + (rate * 0.12) as usize {
            let drop = fill - target;
            read += drop as u64;
            fill -= drop;
            s.smoothed_fill = fill as f64;
            s.quick_fill = fill as f64;
            self.overflows.fetch_add(1, Ordering::Relaxed);
        }

        // What a stall left behind (the sound that arrived all at once after it) is delay for
        // as long as it stays. A pause in it is passed over, which nobody hears...
        s.quick_fill += (fill as f64 - s.quick_fill) * 0.1;
        let behind = s.quick_fill - target as f64;
        if behind > rate * CATCH_UP_ABOVE {
            let most = ((behind - rate * CATCH_UP_ABOVE * 0.5) as usize).min(fill.saturating_sub(target));
            let passed = self.quiet_run(read, most, (rate * QUIET_RUN) as usize);
            if passed > 0 {
                read += passed as u64;
                fill -= passed;
                s.smoothed_fill -= passed as f64;
                s.quick_fill -= passed as f64;
            }
        }

        // Slow control loop on the average fill level.
        s.smoothed_fill += (fill as f64 - s.smoothed_fill) * 0.02;
        let error = s.smoothed_fill - target as f64;
        let deadband = rate * 0.003;
        let mut ratio = 1.0;
        if error.abs() > deadband {
            ratio = 1.0 + (error / rate * 0.25).clamp(-0.005, 0.005);
        }
        // ...and the rest is played a shade fast until it is gone, which takes seconds where
        // the loop above, made for two clocks drifting apart, would take a minute.
        let behind = s.quick_fill - target as f64;
        if behind > rate * CATCH_UP_ABOVE {
            ratio = ratio.max(1.0 + ((behind / rate - CATCH_UP_ABOVE) * 2.0).min(CATCH_UP_RATE));
        }

        // A dip is over, and counts, when the buffer is fuller again than it was. (One that
        // ends with the buffer dry is a stall, and is looked at when that is over.)
        let dip = target.saturating_sub(fill);
        if dip < s.dipping {
            s.dips[s.part] = s.dips[s.part].max(s.dipping);
        }
        s.dipping = dip;
        let needed = (frames as f64 * ratio + s.frac).ceil() as usize + 1;
        let mut index = (read % capacity as u64) as usize;
        if fill < needed {
            // Underrun: play out what's left, then silence. (Whether to hold more from now on
            // is settled when sound arrives again and it is known how long this lasted.)
            let available = fill;
            let playable = available.min(frames);
            for f in 0..playable {
                for c in 0..channels {
                    out[f * channels + c] = self.sample(index, c);
                }
                index += 1;
                if index == capacity {
                    index = 0;
                }
            }
            if available < frames {
                out[available * channels..total].fill(0.0);
            }
            read += playable as u64;
            fill -= playable;
            if fill == 0 || available < frames {
                read += fill as u64;
                s.buffering = true;
                self.underruns.fetch_add(1, Ordering::Relaxed);
                s.starving = Some(frames - playable);
                s.ran_dry_at = target;
                s.dipping = 0;
            }
            self.read.store(read, Ordering::Release);
            return;
        }

        if ratio == 1.0 && s.frac == 0.0 {
            for f in 0..frames {
                for c in 0..channels {
                    out[f * channels + c] = self.sample(index, c);
                }
                index += 1;
                if index == capacity {
                    index = 0;
                }
            }
            read += frames as u64;
        } else {
            // Linear interpolation at a ratio within ±0.5% of unity.
            let mut pos = s.frac;
            let mut base = index;
            let mut consumed = 0usize;
            for f in 0..frames {
                let whole = pos as usize;
                if whole > 0 {
                    base += whole;
                    if base >= capacity {
                        base -= capacity;
                    }
                    consumed += whole;
                    pos -= whole as f64;
                }
                let next = if base + 1 == capacity { 0 } else { base + 1 };
                let t = pos as f32;
                for c in 0..channels {
                    let a = self.sample(base, c);
                    let b = self.sample(next, c);
                    out[f * channels + c] = a + (b - a) * t;
                }
                pos += ratio;
            }
            let whole = pos as usize;
            consumed += whole;
            s.frac = pos - whole as f64;
            read += consumed as u64;
        }
        self.read.store(read, Ordering::Release);

    }

    /// How much to hold to see a dip of `deepest` frames through when the device takes
    /// `frames` at a time: the dip, what the device takes at once, and a little over.
    fn to_hold(&self, deepest: usize, frames: usize) -> usize {
        let wanted = deepest.saturating_add(frames).saturating_add((self.sample_rate * MARGIN) as usize);
        wanted.clamp(self.min_target, self.max_target.max(self.min_target))
    }

    /// `frames` more have gone by. Every time a part of the time looked back over is full, the
    /// oldest is forgotten and the target is set to what the rest calls for: down, once the
    /// stalls it was raised for have stopped (every millisecond of it is delay), and up by the
    /// little it takes when the buffer has come close to running dry. Returns the target.
    fn look_back(&self, s: &mut Consumer, frames: usize, target: usize) -> usize {
        s.part_frames += frames;
        if s.part_frames < (self.sample_rate * MEMORY_PART) as usize {
            return target;
        }
        s.part_frames = 0;
        s.part = (s.part + 1) % MEMORY_PARTS;
        s.dips[s.part] = 0;
        s.dry[s.part] = 0;
        s.stalls[s.part] = 0;
        let wanted = self.to_hold(s.dips.iter().copied().max().unwrap_or(0), frames);
        let steady = (self.sample_rate * STEADY) as usize;
        if wanted > target || wanted + steady < target {
            self.target.store(wanted, Ordering::Relaxed);
            return wanted;
        }
        target
    }

    /// The buffer ran dry, and `needed` frames in it would have seen the stall through.
    /// Returns the target from now on.
    fn ran_dry(&self, s: &mut Consumer, needed: usize, frames: usize, target: usize) -> usize {
        // A stall longer than is ever held for: the sender stopped, or the link is gone.
        // Holding more would not have helped, and is not done on its account.
        if self.to_hold(needed, frames) >= self.max_target {
            return target;
        }
        s.stalls[s.part] = s.stalls[s.part].max(needed);
        s.dry[s.part] = s.dry[s.part].saturating_add(1);
        let times: usize = s.dry.iter().map(|n| *n as usize).sum();
        let longest = s.stalls.iter().copied().max().unwrap_or(0);
        let wanted = self.to_hold(longest.max(s.dips.iter().copied().max().unwrap_or(0)), frames);
        if wanted > target && (wanted - target <= (self.sample_rate * CHEAP_RAISE) as usize || times > 1) {
            // Held for from now on, and for as long as they are remembered.
            for (dip, stall) in s.dips.iter_mut().zip(&mut s.stalls) {
                *dip = (*dip).max(std::mem::take(stall));
            }
            self.target.store(wanted, Ordering::Relaxed);
            return wanted;
        }
        target
    }

    /// How many frames from `read` on, `most` at the most, are a pause that can be passed
    /// over: quiet on every channel, for at least `least` frames together. 0 if what comes
    /// next is not one. Takes no lock and allocates nothing.
    fn quiet_run(&self, read: u64, most: usize, least: usize) -> usize {
        if most < least.max(1) {
            return 0;
        }
        let mut index = (read % self.capacity as u64) as usize;
        let mut run = 0;
        while run < most {
            if (0..self.channels).any(|c| self.sample(index, c).abs() > QUIET) {
                break;
            }
            run += 1;
            index += 1;
            if index == self.capacity {
                index = 0;
            }
        }
        if run >= least { run } else { 0 }
    }
}

/// Collects arbitrary-sized blocks of float audio and emits fixed-size Int16 packets.
/// For one thread. Allocates nothing once it has seen its largest block.
pub struct PcmPacketizer {
    pub channels: usize,
    pub frames_per_packet: usize,
    /// Little-endian Int16 samples waiting for a whole packet's worth.
    pending: Vec<u8>,
    timestamp: u32,
}

impl PcmPacketizer {
    pub fn new(channels: usize) -> Self {
        Self::with(channels, AudioWire::FRAMES_PER_PACKET)
    }

    pub fn with(channels: usize, frames_per_packet: usize) -> Self {
        Self { channels, frames_per_packet, pending: Vec::with_capacity(frames_per_packet * channels * 2 * 8), timestamp: 0 }
    }

    #[inline]
    fn convert(v: f32) -> [u8; 2] {
        ((v * 32767.0).round().clamp(-32768.0, 32767.0) as i16).to_le_bytes()
    }

    /// Append interleaved frames. `emit` gets each packet that is completed: its payload and the
    /// timestamp (in frames) of its first frame.
    pub fn append_interleaved(&mut self, samples: &[f32], emit: impl FnMut(&[u8], u32)) {
        let whole = samples.len() - samples.len() % self.channels;
        for &v in &samples[..whole] {
            self.pending.extend_from_slice(&Self::convert(v));
        }
        self.flush(emit);
    }

    /// Append planar (one buffer per channel) frames, mapping source channels onto ours.
    pub fn append_planar(&mut self, buffers: &[&[f32]], frames: usize, emit: impl FnMut(&[u8], u32)) {
        if buffers.is_empty() {
            return;
        }
        for f in 0..frames {
            if self.channels == 1 && buffers.len() > 1 {
                let sum: f32 = buffers.iter().map(|b| b[f]).sum();
                self.pending.extend_from_slice(&Self::convert(sum / buffers.len() as f32));
            } else {
                for c in 0..self.channels {
                    self.pending.extend_from_slice(&Self::convert(buffers[c.min(buffers.len() - 1)][f]));
                }
            }
        }
        self.flush(emit);
    }

    pub fn reset(&mut self) {
        self.pending.clear();
    }

    fn flush(&mut self, mut emit: impl FnMut(&[u8], u32)) {
        let bytes_per_packet = self.frames_per_packet * self.channels * 2;
        let mut offset = 0;
        while self.pending.len() - offset >= bytes_per_packet {
            emit(&self.pending[offset..offset + bytes_per_packet], self.timestamp);
            self.timestamp = self.timestamp.wrapping_add(self.frames_per_packet as u32);
            offset += bytes_per_packet;
        }
        if offset > 0 {
            self.pending.drain(..offset);
        }
    }
}

/// A queue of interleaved `f32` samples from one thread to another, neither of which may wait:
/// how sound gets off a real-time capture thread. What doesn't fit is dropped.
pub struct SampleFifo {
    storage: Box<[AtomicU32]>,
    write: AtomicUsize,
    read: AtomicUsize,
}

impl SampleFifo {
    /// Room for `capacity` samples.
    pub fn new(capacity: usize) -> Self {
        Self { storage: (0..capacity.max(1) + 1).map(|_| AtomicU32::new(0)).collect(), write: AtomicUsize::new(0), read: AtomicUsize::new(0) }
    }

    /// Samples waiting to be popped.
    pub fn len(&self) -> usize {
        let (w, r) = (self.write.load(Ordering::Acquire), self.read.load(Ordering::Acquire));
        (w + self.storage.len() - r) % self.storage.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// For the one writing thread. Returns how many samples were taken (all, unless it is full).
    pub fn push(&self, samples: &[f32]) -> usize {
        let size = self.storage.len();
        let mut w = self.write.load(Ordering::Relaxed);
        let r = self.read.load(Ordering::Acquire);
        let free = (r + size - w - 1) % size;
        let n = samples.len().min(free);
        for &v in &samples[..n] {
            self.storage[w].store(v.to_bits(), Ordering::Relaxed);
            w += 1;
            if w == size {
                w = 0;
            }
        }
        self.write.store(w, Ordering::Release);
        n
    }

    /// For the one reading thread. Returns how many samples were written to `out`.
    pub fn pop(&self, out: &mut [f32]) -> usize {
        let size = self.storage.len();
        let mut r = self.read.load(Ordering::Relaxed);
        let w = self.write.load(Ordering::Acquire);
        let available = (w + size - r) % size;
        let n = out.len().min(available);
        for slot in &mut out[..n] {
            *slot = f32::from_bits(self.storage[r].load(Ordering::Relaxed));
            r += 1;
            if r == size {
                r = 0;
            }
        }
        self.read.store(r, Ordering::Release);
        n
    }

    /// Forget what is waiting. For the reading thread.
    pub fn clear(&self) {
        self.read.store(self.write.load(Ordering::Acquire), Ordering::Release);
    }
}
