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

/// What only the pulling side touches.
struct Consumer {
    frac: f64,
    buffering: bool,
    smoothed_fill: f64,
    clean_since: usize,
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
            consumer: UnsafeCell::new(Consumer { frac: 0.0, buffering: true, smoothed_fill: min_target as f64, clean_since: 0, generation: 0 }),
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
        }
        let mut fill = (written - read) as usize;

        if s.buffering {
            if fill >= target {
                s.buffering = false;
                s.smoothed_fill = fill as f64;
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
            self.overflows.fetch_add(1, Ordering::Relaxed);
        }

        // Slow control loop on the average fill level.
        s.smoothed_fill += (fill as f64 - s.smoothed_fill) * 0.02;
        let error = s.smoothed_fill - target as f64;
        let deadband = rate * 0.003;
        let mut ratio = 1.0;
        if error.abs() > deadband {
            ratio = 1.0 + (error / rate * 0.25).clamp(-0.005, 0.005);
        }

        let needed = (frames as f64 * ratio + s.frac).ceil() as usize + 1;
        let mut index = (read % capacity as u64) as usize;
        if fill < needed {
            // Underrun: play out what's left, then silence, and hold more next time.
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
                target = self.max_target.min(target + (rate * 0.010) as usize);
                self.target.store(target, Ordering::Relaxed);
                s.clean_since = 0;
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

        // After a long clean stretch, drift the target back down toward the minimum.
        s.clean_since += frames;
        if s.clean_since > (rate * 20.0) as usize && target > self.min_target {
            self.target.store(self.min_target.max(target - (rate * 0.005) as usize), Ordering::Relaxed);
            s.clean_since = 0;
        }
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
