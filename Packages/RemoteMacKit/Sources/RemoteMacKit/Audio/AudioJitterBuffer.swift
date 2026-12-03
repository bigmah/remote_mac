import Foundation

public enum AudioWire {
    public static let sampleRate: Double = 48_000
    /// 5 ms packets: small enough to fit one datagram in stereo and to keep latency low.
    public static let framesPerPacket = 240
}

/// Network → audio-device elastic buffer.
///
/// Packets arrive on a network queue with jitter and on the *sender's* sample clock; the
/// audio device pulls on its own real-time thread and clock. The buffer holds a small
/// target amount of audio and nudges its playback rate by a fraction of a percent to
/// cancel clock drift, so it neither grows (latency) nor runs dry (glitches).
///
/// Samples are interleaved Float32. `pull` is safe on a real-time thread.
public final class AudioJitterBuffer {
    public let channels: Int
    public let sampleRate: Double

    public struct Stats {
        public var underruns = 0
        public var overflows = 0
        public var lostPackets = 0
        public var bufferedMs: Double = 0
        public var targetMs: Double = 0
    }

    private let capacity: Int // frames
    private let storage: UnsafeMutablePointer<Float>
    private var readIndex = 0 // frames
    private var fill = 0 // frames
    private var frac: Double = 0
    private var buffering = true
    private var expectedSeq: UInt32?
    private var smoothedFill: Double = 0
    private var cleanSince = 0
    private let lock = UnfairLock()
    private var _stats = Stats()

    private let minTarget: Int
    private let maxTarget: Int
    private var target: Int

    /// - Parameters:
    ///   - targetMs: steady-state latency to hold. Grows automatically if the link is jittery.
    public init(channels: Int, sampleRate: Double = AudioWire.sampleRate, targetMs: Double = 30, maxTargetMs: Double = 160) {
        self.channels = channels
        self.sampleRate = sampleRate
        capacity = Int(sampleRate) // one second
        storage = .allocate(capacity: capacity * channels)
        storage.initialize(repeating: 0, count: capacity * channels)
        minTarget = Int(targetMs / 1000 * sampleRate)
        maxTarget = Int(maxTargetMs / 1000 * sampleRate)
        target = minTarget
        smoothedFill = Double(minTarget)
    }

    deinit { storage.deallocate() }

    public var stats: Stats {
        lock.withLock {
            var s = _stats
            s.bufferedMs = Double(fill) / sampleRate * 1000
            s.targetMs = Double(target) / sampleRate * 1000
            return s
        }
    }

    public func reset() {
        lock.withLock {
            readIndex = 0
            fill = 0
            frac = 0
            buffering = true
            expectedSeq = nil
            smoothedFill = Double(target)
        }
    }

    /// Push one packet of interleaved Int16 little-endian PCM.
    public func push(seq: UInt32, int16 data: Data) {
        let frames = data.count / (2 * channels)
        guard frames > 0 else { return }
        data.withUnsafeBytes { (raw: UnsafeRawBufferPointer) in
            let src = raw.bindMemory(to: Int16.self)
            lock.lock()
            defer { lock.unlock() }
            guard admit(seq: seq, frames: frames) else { return }
            var w = (readIndex + fill) % capacity
            let scale: Float = 1.0 / 32768.0
            for f in 0..<frames {
                let base = w * channels
                for c in 0..<channels {
                    storage[base + c] = Float(Int16(littleEndian: src[f * channels + c])) * scale
                }
                w += 1
                if w == capacity { w = 0 }
            }
            fill += frames
        }
    }

    /// Push interleaved Float32 frames directly (same-process use and tests).
    public func push(seq: UInt32, float samples: UnsafePointer<Float>, frames: Int) {
        guard frames > 0 else { return }
        lock.lock()
        defer { lock.unlock() }
        guard admit(seq: seq, frames: frames) else { return }
        var w = (readIndex + fill) % capacity
        for f in 0..<frames {
            for c in 0..<channels { storage[w * channels + c] = samples[f * channels + c] }
            w += 1
            if w == capacity { w = 0 }
        }
        fill += frames
    }

    /// Sequence bookkeeping and overflow protection. Call with the lock held.
    private func admit(seq: UInt32, frames: Int) -> Bool {
        if let expected = expectedSeq {
            let delta = Int32(bitPattern: seq &- expected)
            if delta < 0 { return false } // late or duplicate
            if delta > 0 {
                _stats.lostPackets += Int(delta)
                // Keep the timeline intact for small gaps by inserting silence; resync on big ones.
                if delta <= 4 {
                    insertSilence(min(Int(delta) * frames, capacity - fill))
                } else {
                    fill = 0
                    buffering = true
                }
            }
        }
        expectedSeq = seq &+ 1
        if fill + frames > capacity {
            // The consumer stopped pulling; keep only the newest target's worth.
            let keep = min(target, fill)
            readIndex = (readIndex + fill - keep) % capacity
            fill = keep
            _stats.overflows += 1
        }
        return true
    }

    private func insertSilence(_ frames: Int) {
        guard frames > 0 else { return }
        var w = (readIndex + fill) % capacity
        for _ in 0..<frames {
            for c in 0..<channels { storage[w * channels + c] = 0 }
            w += 1
            if w == capacity { w = 0 }
        }
        fill += frames
    }

    /// Fill `out` with `frames` interleaved frames. Outputs silence while (re)buffering.
    public func pull(into out: UnsafeMutablePointer<Float>, frames: Int) {
        lock.lock()
        defer { lock.unlock() }
        let total = frames * channels

        if buffering {
            if fill >= target {
                buffering = false
                smoothedFill = Double(fill)
                frac = 0
            } else {
                for i in 0..<total { out[i] = 0 }
                return
            }
        }

        // Far too much buffered (the device stalled, or a burst arrived): jump back to target.
        if fill > target + Int(sampleRate * 0.12) {
            let drop = fill - target
            readIndex = (readIndex + drop) % capacity
            fill -= drop
            smoothedFill = Double(fill)
            _stats.overflows += 1
        }

        // Slow control loop on the average fill level.
        smoothedFill += (Double(fill) - smoothedFill) * 0.02
        let error = smoothedFill - Double(target)
        let deadband = sampleRate * 0.003
        var ratio = 1.0
        if abs(error) > deadband {
            ratio = 1.0 + max(-0.005, min(0.005, error / sampleRate * 0.25))
        }

        let needed = Int((Double(frames) * ratio + frac).rounded(.up)) + 1
        if fill < needed {
            // Underrun: play out what's left, then silence, and hold more next time.
            let available = fill
            var r = readIndex
            for f in 0..<min(available, frames) {
                for c in 0..<channels { out[f * channels + c] = storage[r * channels + c] }
                r += 1
                if r == capacity { r = 0 }
            }
            if available < frames {
                for i in (available * channels)..<total { out[i] = 0 }
            }
            readIndex = r
            fill -= min(available, frames)
            if fill == 0 || available < frames {
                fill = 0
                buffering = true
                _stats.underruns += 1
                target = min(maxTarget, target + Int(sampleRate * 0.010))
                cleanSince = 0
            }
            return
        }

        if ratio == 1.0, frac == 0 {
            var r = readIndex
            let first = min(frames, capacity - r)
            memcpy(out, storage + r * channels, first * channels * MemoryLayout<Float>.size)
            if first < frames {
                memcpy(out + first * channels, storage, (frames - first) * channels * MemoryLayout<Float>.size)
            }
            r = (r + frames) % capacity
            readIndex = r
            fill -= frames
        } else {
            // Linear interpolation at a ratio within ±0.5% of unity.
            var pos = frac
            var base = readIndex
            var consumed = 0
            for f in 0..<frames {
                let whole = Int(pos)
                if whole > 0 {
                    base += whole
                    if base >= capacity { base -= capacity }
                    consumed += whole
                    pos -= Double(whole)
                }
                let next = base + 1 == capacity ? 0 : base + 1
                let t = Float(pos)
                for c in 0..<channels {
                    let a = storage[base * channels + c]
                    let b = storage[next * channels + c]
                    out[f * channels + c] = a + (b - a) * t
                }
                pos += ratio
            }
            let whole = Int(pos)
            consumed += whole
            frac = pos - Double(whole)
            readIndex = (readIndex + consumed) % capacity
            fill -= consumed
        }

        // After a long clean stretch, drift the target back down toward the minimum.
        cleanSince += frames
        if cleanSince > Int(sampleRate * 20), target > minTarget {
            target = max(minTarget, target - Int(sampleRate * 0.005))
            cleanSince = 0
        }
    }
}

/// Collects arbitrary-sized blocks of float audio and emits fixed-size Int16 packets.
/// Not thread-safe: feed it from one thread.
public final class PCMPacketizer {
    public let channels: Int
    public let framesPerPacket: Int
    private var pending: [Int16] = []
    private var timestamp: UInt32 = 0

    /// (packet payload, timestamp of its first frame)
    public var onPacket: ((Data, UInt32) -> Void)?

    public init(channels: Int, framesPerPacket: Int = AudioWire.framesPerPacket) {
        self.channels = channels
        self.framesPerPacket = framesPerPacket
        pending.reserveCapacity(framesPerPacket * channels * 4)
    }

    @inline(__always) private func convert(_ v: Float) -> Int16 {
        Int16(max(-32768, min(32767, (v * 32767).rounded()))).littleEndian
    }

    /// Append interleaved frames.
    public func append(interleaved samples: UnsafePointer<Float>, frames: Int) {
        for i in 0..<(frames * channels) { pending.append(convert(samples[i])) }
        flush()
    }

    /// Append planar (one buffer per channel) frames, mapping source channels onto ours.
    public func append(planar buffers: [UnsafePointer<Float>], frames: Int) {
        guard !buffers.isEmpty else { return }
        for f in 0..<frames {
            if channels == 1, buffers.count > 1 {
                var sum: Float = 0
                for b in buffers { sum += b[f] }
                pending.append(convert(sum / Float(buffers.count)))
            } else {
                for c in 0..<channels { pending.append(convert(buffers[min(c, buffers.count - 1)][f])) }
            }
        }
        flush()
    }

    public func reset() {
        pending.removeAll(keepingCapacity: true)
    }

    private func flush() {
        let samplesPerPacket = framesPerPacket * channels
        var offset = 0
        while pending.count - offset >= samplesPerPacket {
            let data = pending[offset..<(offset + samplesPerPacket)].withUnsafeBufferPointer { Data(buffer: $0) }
            onPacket?(data, timestamp)
            timestamp &+= UInt32(framesPerPacket)
            offset += samplesPerPacket
        }
        if offset > 0 { pending.removeFirst(offset) }
    }
}
