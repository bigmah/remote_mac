import Foundation

/// Decides when each video frame should reach the screen.
///
/// Frames are captured at a perfectly even cadence but arrive with a little jitter (encode time,
/// Wi-Fi, scheduling). Shown the moment they arrive, that jitter becomes uneven motion. Instead,
/// during continuous motion each frame is shown at `capture time + a constant`, where the constant
/// is just large enough to cover the transit times actually being observed — typically a few
/// milliseconds more than the fastest. The result is the sender's cadence reproduced exactly, like
/// video playback. Late frames, isolated updates such as the echo of a keystroke, and re-encodes of a
/// still picture are shown immediately.
///
/// The two clocks do not need to be synchronised: only differences are used.
public struct PlayoutScheduler {
    /// Upper bound on the delay added on top of the fastest recent transit. Beyond this,
    /// smoothness is given up for responsiveness.
    public var maxDelay: Double = 0.040
    /// Safety margin on top of the measured jitter.
    public var margin: Double = 0.0015
    /// Which share of frames should arrive in time to be shown on schedule.
    public var coverage: Double = 0.95
    /// A frame that follows a gap longer than this (i.e. content changing slower than ~20 fps) is an
    /// isolated update, not part of a motion: even spacing would buy nothing, so it is shown at once.
    public var burstGap: Double = 0.05
    /// Observations older than this are forgotten (clock drift, changed conditions).
    public var memory: Double = 8
    /// The first frames of a stream (a large keyframe, the encoder and the radios waking up) are slow in
    /// ways the rest will not be: what they taught is thrown away after this many frames.
    public var warmupFrames = 30

    private var samples: [(arrival: Double, transit: Double)] = []
    private var next = 0
    private var offset: Double?
    private var fastest: Double = 0
    private var lastArrival: Double = -.infinity
    private var lastTarget: Double = -.infinity
    private var lateRun = 0
    private var warmedUp = 0
    private let window: Int

    /// Delay currently added on top of the fastest recent transit (seconds).
    public var currentDelay: Double { offset.map { max(0, $0 - fastest) } ?? 0 }

    public init(window: Int = 240) {
        self.window = max(16, window)
        samples.reserveCapacity(self.window)
    }

    public mutating func reset() {
        samples.removeAll(keepingCapacity: true)
        next = 0
        offset = nil
        lateRun = 0
        warmedUp = 0
    }

    /// - Parameters:
    ///   - capture: when the frame was captured, on the sender's clock (seconds).
    ///   - arrival: when the frame became ready to show, on the local clock (seconds).
    ///   - still: the sender marked the frame as a re-encode of the picture already on screen.
    /// - Returns: the local time at which to show it (never earlier than `arrival`).
    public mutating func schedule(capture: Double, arrival: Double, still: Bool = false) -> Double {
        // A still picture being sharpened is not motion: there is no cadence to keep, and its timing says
        // nothing about the next real frame (which is then an isolated update, shown at once).
        if still { return present(arrival, at: arrival) }
        let transit = arrival - capture
        let isolated = arrival - lastArrival > burstGap
        lastArrival = arrival
        // Isolated updates are shown immediately and teach us nothing about jitter during motion
        // (the first frame after a pause is typically slower: everything along the way was idle).
        if isolated { return present(arrival, at: arrival) }

        // A sustained shift (new route, different Wi-Fi rate, a clock step) is a new normal, not jitter.
        if !samples.isEmpty, abs(transit - fastest) > maxDelay {
            lateRun += 1
            if lateRun >= 90 || abs(transit - fastest) > 2 { reset() }
        } else {
            lateRun = 0
        }

        // Remember this observation, unless it is a straggler that no acceptable delay would cover anyway
        // (the first keyframe, a Wi-Fi stall): those must not inflate the delay for everything else.
        if samples.isEmpty || transit <= fastest + maxDelay {
            if samples.count < window {
                samples.append((arrival, transit))
            } else {
                samples[next] = (arrival, transit)
                next = (next + 1) % window
            }
            if warmedUp < warmupFrames {
                warmedUp += 1
                if warmedUp == warmupFrames {
                    samples.removeAll(keepingCapacity: true)
                    samples.append((arrival, transit))
                    next = 0
                    offset = nil
                }
            }
        }
        let horizon = arrival - memory
        var recent: [Double] = []
        recent.reserveCapacity(samples.count)
        for sample in samples where sample.arrival >= horizon { recent.append(sample.transit) }
        recent.sort()
        guard let quickest = recent.first else { return present(arrival, at: arrival) }
        fastest = quickest
        // Stragglers recorded before the fastest transit was known don't count either.
        while let slowest = recent.last, slowest > quickest + maxDelay { recent.removeLast() }
        let wanted = min(quickest + maxDelay, recent[min(recent.count - 1, Int(Double(recent.count) * coverage))] + margin)
        // Grow at once when jitter appears. Shrink gently so the cadence is not disturbed — a little
        // quicker while far above what is needed (after start-up, or once a rough patch has passed).
        if let current = offset, wanted < current {
            let surplus = current - wanted
            offset = current - surplus * (surplus > 0.005 ? 0.05 : 0.01)
        } else {
            offset = wanted
        }
        offset = min(offset!, quickest + maxDelay)

        return present(arrival, at: capture + offset!)
    }

    private mutating func present(_ arrival: Double, at wanted: Double) -> Double {
        var target = max(wanted, arrival) // late: show now
        if target <= lastTarget { target = lastTarget + 0.0005 } // never out of order
        lastTarget = target
        return target
    }
}
