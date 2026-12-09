import Foundation

/// Decides which decoded frame goes up at each refresh of the viewer's display.
///
/// A screen shows a new picture only when it refreshes — every 8.3 ms at 120 Hz. Frames leave the host
/// at an even cadence but arrive with a few milliseconds of jitter each (encode time, Wi-Fi,
/// scheduling), and handed to the screen as they arrive they land on its refreshes unevenly: two in one
/// interval (one is never seen), none in the next (the old one stays up twice as long). At 120 fps that
/// is constant judder even though every frame "arrived".
///
/// Here the viewer asks, just before each refresh, for the frame to show. Each frame of a motion is due at its
/// capture time plus a constant, so the host's cadence is reproduced exactly on the refresh grid. The
/// constant is the smallest that lets frames arrive in time, found from how the frames actually fare:
///
/// * It is kept half a refresh away from the refreshes themselves (a phase lock), so that timing noise
///   and the slow drift between two Macs' clocks never flip a frame from one refresh to the next.
/// * It grows by a refresh when frames keep arriving just after theirs has passed, and shrinks by one
///   when nearly every frame has been arriving more than a refresh early. Each change costs one repeated
///   or skipped frame, instead of the flurry of them an unlocked schedule produces.
///
/// A frame that still arrives too late is passed over for a newer one: after a network stall the picture
/// jumps to the present instead of replaying the past, and a stall does not make everything after it
/// wait longer. Isolated updates — the echo of a keystroke — and re-encodes of a still picture go up at
/// the next refresh.
///
/// The two Macs' clocks need not be synchronised: only differences are used.
public struct FramePacer<Payload> {
    public struct Settings {
        /// Hold frames to an even schedule. Off: every refresh shows the newest frame that has arrived.
        public var smooth = true
        /// The most a frame is ever held beyond the quickest recent transit (seconds). Past this,
        /// smoothness gives way to responsiveness.
        public var maxWait = 0.050
        /// A frame captured this long after the one before is an isolated update, not part of a motion:
        /// even spacing would buy nothing, so it is shown at once.
        public var burstGap = 0.050
        /// With no frames for this long, the schedule is found afresh (the clocks drift, paths change).
        /// Through shorter pauses it is kept, so that a motion resumes on exactly the beat it left off.
        public var staleAfter = 20.0
        /// Frames kept waiting at most. More means nobody is asking (the window is hidden): old ones go.
        public var queueLimit = 16
        public init() {}
    }

    public struct Stats: Equatable {
        /// Frames handed to the display.
        public var shown = 0
        /// Frames that were never shown: a newer one was due by the time they could have been.
        public var skipped = 0
        /// Frames of a motion that arrived after the refresh they were meant for.
        public var late = 0
        /// Times the schedule moved a refresh later (frames kept arriving late) or earlier (all early).
        public var slipsLater = 0
        public var slipsEarlier = 0
    }

    /// What `take` hands back.
    public struct Shown {
        public let payload: Payload
        /// When it was captured, on the sender's clock (seconds).
        public let capture: Double
        public let still: Bool
        /// Part of a motion, held to the schedule (as opposed to an isolated update or a still).
        public let paced: Bool
        /// How long it waited here between arriving and being handed over (seconds).
        public let waited: Double
    }

    public var settings: Settings
    public private(set) var stats = Stats()
    /// How long frames of a motion are currently held beyond the quickest recent transit (seconds).
    public var currentWait: Double { max(0, (offset ?? 0) - (base ?? 0)) }
    public var isEmpty: Bool { queue.isEmpty }

    private struct Entry {
        var payload: Payload
        var capture: Double
        var ready: Double
        var due: Double
        var still: Bool
        var paced: Bool
        /// Arrived on the heels of the frame before it, far closer than they were captured: they were
        /// held up together somewhere (a stall), which says nothing about ordinary jitter.
        var clumped: Bool
    }

    private var queue: [Entry] = []
    /// due = capture + offset, for frames of a motion. Nil until there is something to base it on.
    private var offset: Double?
    /// The quickest recent transit (ready − capture): the floor under `offset`.
    private var base: Double?
    private var transits: [(ready: Double, transit: Double)] = []
    /// What `offset − base` settled at, kept across pauses: the path's jitter outlasts them.
    private var rememberedWait: Double = 0.004
    private var settlingUntil: Double = -.infinity
    private var lastCapture: Double = -.infinity
    private var lastReady: Double = -.infinity
    // The refresh before this one: its place on the refresh grid, and when it was actually served.
    private var previousDecision: Double = -.infinity
    private var previousRun: Double = -.infinity
    /// Smoothed distance from "now" to the grid time handed to `take` (see there).
    private var lead: Double?
    private var leadOutliers = 0
    private var lastPeriod = 0.008
    // How frames of a motion have fared: time to spare before their refresh (negative: late by that much).
    private var spares: [(time: Double, spare: Double)] = []
    private var lateRun = 0
    private var checks = 0
    /// When the schedule was last found afresh, and whether it has been corrected since.
    private var anchored: Double = -.infinity
    private var adjusted = false
    private var lastSlip: Double = -.infinity
    private var lastSlipLater: Double = -.infinity

    public init(settings: Settings = Settings()) {
        self.settings = settings
        queue.reserveCapacity(settings.queueLimit + 1)
    }

    /// Forget everything learned and drop what is waiting (a new stream, or a setting changed).
    public mutating func reset() {
        queue.removeAll(keepingCapacity: true)
        forgetSchedule()
        rememberedWait = 0.004
        lastCapture = -.infinity
        lastReady = -.infinity
        previousDecision = -.infinity
        previousRun = -.infinity
        lead = nil
        leadOutliers = 0
        anchored = -.infinity
        adjusted = false
        lastSlip = -.infinity
        lastSlipLater = -.infinity
    }

    private mutating func forgetSchedule() {
        transits.removeAll(keepingCapacity: true)
        spares.removeAll(keepingCapacity: true)
        offset = nil
        base = nil
        lateRun = 0
    }

    // MARK: Frames in

    /// A frame has been decoded.
    ///
    /// - Parameters:
    ///   - capture: when it was captured, on the sender's clock (seconds).
    ///   - ready: when it became ready to show, on the local clock (seconds).
    ///   - still: the sender marked it as a re-encode of the picture already on screen.
    public mutating func push(_ payload: Payload, capture: Double, ready: Double, still: Bool = false) {
        var entry = Entry(payload: payload, capture: capture, ready: ready, due: ready, still: still, paced: false, clumped: false)
        if !still, settings.smooth {
            let gap = capture - lastCapture
            let isolated = gap > settings.burstGap || gap <= 0
            if ready - lastReady > settings.staleAfter { forgetSchedule() }
            entry.clumped = !isolated && ready - lastReady < gap * 0.3
            observe(transit: ready - capture, at: ready)
            if !isolated, let offset {
                entry.paced = true
                entry.due = capture + offset
            }
        }
        if !still {
            lastCapture = capture
            lastReady = ready
        }
        queue.append(entry)
        if queue.count > settings.queueLimit {
            let dropped = queue.removeFirst()
            if !dropped.still { stats.skipped += 1 }
        }
    }

    /// Take one more transit (ready − capture) into account: it may be the quickest yet.
    private mutating func observe(transit: Double, at ready: Double) {
        transits.append((ready, transit))
        // The last couple of seconds — but always the last few frames, so that the first one after a
        // pause (usually slow: everything along the way was idle) is not all there is to go on.
        let horizon = ready - 2.5
        if let first = transits.first, first.ready < horizon || transits.count > 512 {
            let keep = transits.count - 16
            var index = 0
            transits.removeAll { entry in
                defer { index += 1 }
                return index < keep && entry.ready < horizon
            }
            if transits.count > 512 { transits.removeFirst(transits.count - 512) }
        }
        var quickest = transit
        for t in transits where t.transit < quickest { quickest = t.transit }
        base = quickest
        guard let current = offset else {
            // Nothing to go on but this: start from the quickest transit seen plus the wait that suited
            // this path before, and let the first frames of the motion pull it down to where it belongs
            // (the very first after a pause is usually slow: everything along the way was idle).
            offset = quickest + rememberedWait
            settlingUntil = ready + 0.25
            anchored = ready
            adjusted = false
            return
        }
        if ready < settlingUntil {
            offset = min(current, quickest + rememberedWait)
        }
        clampOffset()
    }

    private mutating func clampOffset() {
        guard let base, let current = offset else { return }
        // No later than the longest wait allowed. And not much earlier than frames can arrive at all:
        // half a refresh of room is left below for the phase lock to do its centring in. (With only a
        // frame or two to judge by, "can arrive" is not known well enough to push the schedule about.)
        let floor = transits.count >= 8 ? base - lastPeriod / 2 : -Double.infinity
        offset = min(max(current, floor), base + settings.maxWait)
    }

    // MARK: Frames out

    /// The display is about to refresh: which frame should it show? Nil means "keep what is up".
    ///
    /// - Parameters:
    ///   - grid: this refresh's place on the display's own perfectly even timeline — the time it will
    ///     reach the glass, say. Any fixed reference will do as long as it is the same one every call.
    ///     Being exact where `now` jitters with scheduling, it is what the schedule is locked to.
    ///   - now: the local time of this call: the latest a frame may have arrived to be chosen.
    ///   - period: the time between refreshes.
    public mutating func take(grid: Double, now: Double, period: Double) -> Shown? {
        if period > 0 { lastPeriod = period }
        // "Now" on the even timeline: the grid time less its usual distance from the call. One call that
        // comes late does not move it; a distance that has really changed (another display) does.
        let distance = grid - now
        if let l = lead, abs(distance - l) < max(period, 0.004) {
            lead = l + 0.02 * (distance - l)
            leadOutliers = 0
        } else {
            leadOutliers += 1
            if lead == nil || leadOutliers > 20 {
                lead = distance
                leadOutliers = 0
            }
        }
        let decision = grid - (lead ?? distance)
        defer {
            previousDecision = decision
            previousRun = now
        }

        // The newest frame that is due wins. Anything before it was never going to be seen: frames only
        // ever go forwards, and one that is due at once (a still, an isolated update) means whatever
        // motion came before it is over.
        guard let index = queue.lastIndex(where: { !$0.paced || $0.due <= decision }) else { return nil }
        for e in queue[..<index] where !e.still {
            stats.skipped += 1
            if e.paced { note(e, shown: false, decision: decision, now: now, period: period) }
        }
        let entry = queue[index]
        queue.removeFirst(index + 1)
        stats.shown += 1
        if entry.paced { note(entry, shown: true, decision: decision, now: now, period: period) }
        return Shown(payload: entry.payload, capture: entry.capture, still: entry.still, paced: entry.paced, waited: max(0, now - entry.ready))
    }

    /// Learn from how one frame of a motion fared, and adjust the schedule.
    private mutating func note(_ e: Entry, shown: Bool, decision: Double, now: Double, period: Double) {
        guard period > 0, offset != nil else { return }
        // The refresh a frame is meant for is the first one at or after its due time. If that was an
        // earlier one than this, the frame was not here when it was served: it is late.
        let behind = decision - e.due
        let refreshesAgo = Int((behind / period).rounded(.down))
        if refreshesAgo >= 1 {
            // Refreshes that were never served (the window was hidden, the app was held up) are not the
            // network's doing and say nothing.
            guard e.ready > previousRun, now - previousRun < period * 1.6 else { return }
            stats.late += 1
            lateRun += 1
            // Frames held up together and released together are one event, already counted with the
            // first of them.
            if e.clumped { return }
            let itsRefresh = previousRun - Double(refreshesAgo - 1) * period
            spares.append((now, -max(0.0001, e.ready - itsRefresh)))
        } else {
            // Passed over although on time: the schedule itself just moved (see `adjust`). Nothing to learn.
            guard shown, behind >= 0 else { return }
            lateRun = 0
            spares.append((now, max(0, now - e.ready)))
            // Phase lock: nudge the schedule so that frames fall due half-way between refreshes. This
            // changes nothing that is shown — the frame goes up at the same refresh either way — but it
            // keeps timing noise and clock drift from ever flipping one across a refresh.
            offset! += 0.08 * (behind - period / 2)
            clampOffset()
            if now >= settlingUntil, let base { rememberedWait = min(max(offset! - base, 0), settings.maxWait) }
        }
        if spares.count > 600 { spares.removeFirst(spares.count - 600) }
        adjust(now: now, period: period)
    }

    /// Move the whole schedule by a refresh when frames keep arriving late, or all arrive early.
    private mutating func adjust(now: Double, period: Double) {
        guard let base, var current = offset else { return }
        // Every frame late for a while: the path itself has become slower (or the clocks have stepped).
        // What was learned no longer holds; start again from what arrives now.
        if lateRun >= 16 {
            forgetSchedule()
            return
        }
        // Later: two or more frames that missed their refresh in the last three quarters of a second is a
        // pattern, not an accident. Move by enough to save the nearer misses; a stall that no reasonable
        // wait would hide (a Wi-Fi dropout) is not worth holding every later frame for.
        if now - lastSlipLater > 0.15, current < base + settings.maxWait {
            var misses: [Double] = []
            for s in spares.reversed() {
                if now - s.time > 0.75 { break }
                if s.spare < 0 { misses.append(-s.spare) }
            }
            if misses.count >= 2 {
                misses.sort()
                let near = misses[misses.count / 4]
                if near <= period * 2.5 {
                    current += Double(max(1, Int((near / period).rounded(.up)))) * period
                    offset = current
                    clampOffset()
                    stats.slipsLater += 1
                    lastSlipLater = now
                    lastSlip = now
                    adjusted = true
                    spares.removeAll(keepingCapacity: true) // measured against the old schedule
                    return
                }
            }
        }
        // Earlier: only after a quiet while, and only if nearly every frame of the last few seconds would
        // still have made the refresh before its own with a little to spare. A schedule that has only
        // just been found is a guess, and is corrected sooner. (Looked at every few frames: it is the
        // costlier check and nothing about it is urgent.)
        checks &+= 1
        let patience = adjusted ? 1.0 : 0.25
        guard checks % 8 == 0, now - max(lastSlip, anchored) > 2.0 * patience, current > base else { return }
        var recent: [Double] = []
        var oldest = now
        for s in spares.reversed() {
            if now - s.time > 3.0 { break }
            recent.append(s.spare)
            oldest = s.time
        }
        guard recent.count >= Int(90 * patience), now - oldest >= 1.5 * patience else { return }
        recent.sort()
        let low = recent[recent.count / 50] // the 2nd percentile
        let hysteresis = max(0.0015, period / 5)
        guard low > period + hysteresis else { return }
        let steps = min(2, Int(((low - hysteresis) / period).rounded(.down)))
        offset = current - Double(steps) * period
        clampOffset()
        stats.slipsEarlier += 1
        lastSlip = now
        adjusted = true
        spares.removeAll(keepingCapacity: true)
    }
}
