import XCTest
@testable import RemoteMacKit

/// Deterministic random numbers, so a simulated network behaves the same on every run.
private struct SeededRandom: RandomNumberGenerator {
    private var state: UInt64
    init(seed: UInt64) { state = seed &+ 0x9E37_79B9_7F4A_7C15 }
    mutating func next() -> UInt64 {
        state &+= 0x9E37_79B9_7F4A_7C15
        var z = state
        z = (z ^ (z >> 30)) &* 0xBF58_476D_1CE4_E5B9
        z = (z ^ (z >> 27)) &* 0x94D0_49BB_1331_11EB
        return z ^ (z >> 31)
    }
    mutating func unit() -> Double { Double(next() >> 11) / Double(1 << 53) }
}

/// A host streaming to a display through a network, in simulated time: frames are captured on the
/// host's clock, take a while to arrive, and a display asks the pacer for a frame at every refresh.
private struct Simulation {
    var displayHz = 120.0
    var streamHz = 120.0
    var seconds = 30.0
    /// The host's clock runs this much fast (parts per million) and started this far ahead.
    var hostClockPPM = 0.0
    var hostClockAhead = 1234.5
    /// Quickest transit, and how much longer a frame may take (uniform), in seconds.
    var transit = 0.006
    var jitter = 0.0
    /// Every so often the network holds everything for a while (seconds between, seconds held).
    var stallEvery = 0.0
    var stallLength = 0.0
    /// Where the first refresh falls relative to the first frame's arrival: the phase to be unlucky with.
    var phase = 0.0
    /// How unevenly the refresh callback itself runs.
    var callbackNoise = 0.0003
    /// A constant shift applied to every transit from this time on (the path got slower).
    var shiftAt = Double.infinity
    var shift = 0.0
    var smooth = true
    var seed: UInt64 = 1

    struct Result {
        /// For every frame shown: its number, the refresh it went up at, and how long capture → glass took.
        var shown: [(frame: Int, refresh: Int, latency: Double)] = []
        var stats = FramePacer<Int>.Stats()
        var finalWait = 0.0
        var framesSent = 0

        /// Frames whose spacing on screen differs from their spacing at capture by a refresh or more,
        /// counted from `after` seconds in: what the eye sees as a hitch.
        func hitches(after: Double, displayHz: Double, streamHz: Double) -> Int {
            let perFrame = displayHz / streamHz
            var count = 0
            for (a, b) in zip(shown, shown.dropFirst()) where Double(a.refresh) / displayHz >= after {
                let expected = Double(b.frame - a.frame) * perFrame
                if abs(Double(b.refresh - a.refresh) - expected) > 0.5 { count += 1 }
            }
            return count
        }

        func neverShown(after: Double, streamHz: Double) -> Int {
            let first = Int(after * streamHz)
            let seen = Set(shown.map(\.frame))
            return (first..<max(first, framesSent - 20)).filter { !seen.contains($0) }.count
        }

        func medianLatency(after: Double, displayHz: Double) -> Double {
            let values = shown.filter { Double($0.refresh) / displayHz >= after }.map(\.latency).sorted()
            return values.isEmpty ? 0 : values[values.count / 2]
        }
    }

    func run() -> Result {
        var rng = SeededRandom(seed: seed)
        var settings = FramePacer<Int>.Settings()
        settings.smooth = smooth
        var pacer = FramePacer<Int>(settings: settings)
        var result = Result()

        // Every frame's arrival, in order (a network never reorders whole frames here).
        let framePeriod = 1 / streamHz
        let count = Int(seconds * streamHz)
        var arrivals: [(capture: Double, trueCapture: Double, ready: Double)] = []
        var lastReady = -Double.infinity
        for i in 0..<count {
            let trueCapture = Double(i) * framePeriod
            let hostTime = hostClockAhead + trueCapture * (1 + hostClockPPM / 1e6)
            var ready = trueCapture + transit + rng.unit() * jitter
            if trueCapture >= shiftAt { ready += shift }
            if stallEvery > 0 {
                let sinceStall = trueCapture.truncatingRemainder(dividingBy: stallEvery)
                if trueCapture > stallEvery, sinceStall < stallLength { ready = trueCapture - sinceStall + stallLength + transit }
            }
            ready = max(ready, lastReady + 0.00002)
            lastReady = ready
            arrivals.append((hostTime, trueCapture, ready))
        }
        result.framesSent = count

        let period = 1 / displayHz
        let toGlass = 1.5 * period
        var next = 0
        var refresh = 0
        var trueCaptureOf: [Int: Double] = [:]
        while true {
            let run = transit + phase + Double(refresh) * period + rng.unit() * callbackNoise
            if run > seconds + 0.5 { break }
            while next < arrivals.count, arrivals[next].ready <= run {
                pacer.push(next, capture: arrivals[next].capture, ready: arrivals[next].ready)
                trueCaptureOf[next] = arrivals[next].trueCapture
                next += 1
            }
            let grid = transit + phase + Double(refresh) * period + toGlass
            if let shown = pacer.take(grid: grid, now: run, period: period) {
                result.shown.append((shown.payload, refresh, grid - trueCaptureOf[shown.payload]!))
            }
            refresh += 1
        }
        result.stats = pacer.stats
        result.finalWait = pacer.currentWait
        return result
    }
}

final class FramePacerTests: XCTestCase {
    /// A perfect network, whatever the phase between frames and refreshes — including the unlucky ones
    /// where a frame lands right on a refresh: every frame on its own refresh, nothing repeated or lost.
    func testEveryFrameGetsItsOwnRefreshAtAnyPhase() {
        for step in 0..<24 {
            var sim = Simulation()
            sim.seconds = 12
            sim.phase = Double(step) / 24 / 120
            sim.jitter = 0.0004
            sim.seed = UInt64(step)
            let r = sim.run()
            XCTAssertEqual(r.hitches(after: 1.0, displayHz: 120, streamHz: 120), 0, "phase step \(step)")
            XCTAssertEqual(r.neverShown(after: 1.0, streamHz: 120), 0, "phase step \(step)")
            // Half a refresh waiting to fall due, a refresh and a half to the glass, and a little.
            XCTAssertLessThan(r.medianLatency(after: 2, displayHz: 120), sim.transit + 0.0245, "phase step \(step)")
        }
    }

    /// Wi-Fi: every frame up to 5 ms late, independently. Shown as they arrive that is judder on most
    /// frames; paced, it is an even cadence a few milliseconds behind.
    func testWiFiJitterIsAbsorbed() {
        for seed in 1...6 {
            var sim = Simulation()
            sim.jitter = 0.005
            sim.seed = UInt64(seed)
            sim.phase = Double(seed) * 0.0013
            let r = sim.run()
            let hitches = r.hitches(after: 2.0, displayHz: 120, streamHz: 120)
            XCTAssertLessThanOrEqual(hitches, 6, "seed \(seed): \(r.stats)") // of 3360 frames
            XCTAssertLessThan(r.medianLatency(after: 3, displayHz: 120), sim.transit + 0.005 + 0.027, "seed \(seed)")
        }
        // The same network without pacing, for contrast.
        var raw = Simulation()
        raw.jitter = 0.005
        raw.phase = 0.0025
        raw.smooth = false
        XCTAssertGreaterThan(raw.run().hitches(after: 2.0, displayHz: 120, streamHz: 120), 400)
    }

    /// Heavier jitter needs a longer wait; it is found, and given back when the network calms down.
    func testWaitGrowsWithJitterAndShrinksAgain() {
        var rough = Simulation()
        rough.jitter = 0.016
        rough.seconds = 20
        let r = rough.run()
        XCTAssertGreaterThan(r.finalWait, 0.010)
        XCTAssertLessThanOrEqual(r.hitches(after: 6, displayHz: 120, streamHz: 120), 12, "\(r.stats)")

        // Rough for a while, then calm: simulated as a stream whose first part is jittery.
        var pacer = FramePacer<Int>()
        var rng = SeededRandom(seed: 9)
        let period = 1.0 / 120
        var pushed = 0
        var refresh = 0
        var waits: [Double] = []
        while Double(refresh) * period < 24 {
            let run = 0.006 + Double(refresh) * period
            while Double(pushed) * period + 0.004 + (Double(pushed) * period < 8 ? 0.016 : 0.001) <= run + 0.02, true {
                let capture = Double(pushed) * period
                let ready = capture + 0.004 + rng.unit() * (capture < 8 ? 0.016 : 0.001)
                if ready > run { break }
                pacer.push(pushed, capture: capture + 99, ready: ready)
                pushed += 1
            }
            _ = pacer.take(grid: run + 0.012, now: run, period: period)
            if refresh % 120 == 0 { waits.append(pacer.currentWait) }
            refresh += 1
        }
        XCTAssertGreaterThan(waits[7], 0.010, "\(waits)")
        XCTAssertLessThan(waits.last!, 0.0075, "\(waits)")
    }

    /// Two Macs' clocks never agree exactly. A host running a little fast produces a frame too many
    /// every so often: exactly that many are dropped, one at a time, and nothing else is disturbed.
    func testClockDriftCostsOneFrameAtATime() {
        for ppm in [-400.0, 400.0] {
            var sim = Simulation()
            sim.hostClockPPM = 0
            sim.streamHz = 120 * (1 + ppm / 1e6) // frames really come this much faster or slower
            sim.seconds = 60
            sim.jitter = 0.001
            let r = sim.run()
            // 400 ppm over 60 s is 2.9 frames more or fewer than refreshes.
            let hitches = r.hitches(after: 2, displayHz: 120, streamHz: sim.streamHz)
            XCTAssertLessThanOrEqual(hitches, 5, "ppm \(ppm): \(r.stats)")
            XCTAssertGreaterThanOrEqual(hitches, 2, "ppm \(ppm): \(r.stats)")
            XCTAssertLessThan(r.medianLatency(after: 40, displayHz: 120), sim.transit + 0.030, "ppm \(ppm)")
        }
        // A clock that merely reads differently (and drifts) changes nothing that is shown.
        var skewed = Simulation()
        skewed.hostClockPPM = 80
        skewed.hostClockAhead = -5000
        skewed.seconds = 40
        XCTAssertEqual(skewed.run().hitches(after: 2, displayHz: 120, streamHz: 120), 0)
    }

    /// 60 fps on a 120 Hz display: every frame up for exactly two refreshes, never one and three.
    func testHalfRateStreamIsShownEvenly() {
        for seed in 1...4 {
            var sim = Simulation()
            sim.streamHz = 60
            sim.jitter = 0.005
            sim.seed = UInt64(seed)
            sim.phase = Double(seed) * 0.0021
            let r = sim.run()
            XCTAssertLessThanOrEqual(r.hitches(after: 2, displayHz: 120, streamHz: 60), 3, "seed \(seed): \(r.stats)")
            XCTAssertEqual(r.neverShown(after: 2, streamHz: 60), 0, "seed \(seed)")
        }
        // And 30 fps video in a window, on a 60 Hz display.
        var video = Simulation()
        video.displayHz = 60
        video.streamHz = 30
        video.jitter = 0.006
        XCTAssertLessThanOrEqual(video.run().hitches(after: 2, displayHz: 60, streamHz: 30), 3)
    }

    /// A network that stalls for 60 ms every few seconds: the picture jumps to the present each time
    /// (those frames are gone either way), but the stalls do not make everything else wait longer.
    func testStallsAreSkippedOverNotWaitedFor() {
        var sim = Simulation()
        sim.jitter = 0.003
        sim.stallEvery = 2.5
        sim.stallLength = 0.060
        sim.seconds = 40
        let r = sim.run()
        XCTAssertLessThan(r.finalWait, 0.012, "\(r.stats)")
        XCTAssertLessThan(r.medianLatency(after: 5, displayHz: 120), sim.transit + 0.003 + 0.027)
        // 15 stalls of about 7 frames each; everything between them is even.
        let stalls = 15
        XCTAssertLessThanOrEqual(r.hitches(after: 2, displayHz: 120, streamHz: 120), stalls * 3, "\(r.stats)")
        XCTAssertLessThanOrEqual(r.neverShown(after: 2, streamHz: 120), stalls * 9, "\(r.stats)")
    }

    /// The path becomes 25 ms slower for good: a moment of disorder, then even again at the new delay.
    func testFollowsALastingChangeInTransit() {
        var sim = Simulation()
        sim.jitter = 0.002
        sim.shiftAt = 10
        sim.shift = 0.025
        sim.seconds = 30
        let r = sim.run()
        XCTAssertEqual(r.hitches(after: 13, displayHz: 120, streamHz: 120), 0, "\(r.stats)")
        XCTAssertLessThan(r.medianLatency(after: 20, displayHz: 120), sim.transit + 0.025 + 0.002 + 0.027)
    }

    /// Smooth motion off: the newest frame at every refresh, nothing held.
    func testUnpacedShowsNewestFrameAtEachRefresh() {
        var pacer = FramePacer<Int>(settings: { var s = FramePacer<Int>.Settings(); s.smooth = false; return s }())
        pacer.push(1, capture: 10.000, ready: 0.001)
        pacer.push(2, capture: 10.008, ready: 0.002)
        let shown = pacer.take(grid: 0.010, now: 0.003, period: 1.0 / 120)
        XCTAssertEqual(shown?.payload, 2)
        XCTAssertEqual(shown?.paced, false)
        XCTAssertNil(pacer.take(grid: 0.018, now: 0.011, period: 1.0 / 120))
        XCTAssertEqual(pacer.stats.skipped, 1)
    }

    /// The echo of a keystroke, and the passes that sharpen a still picture, go up at the next refresh
    /// however long motion is being held for.
    func testIsolatedUpdatesAndStillsAreNotHeld() {
        var pacer = FramePacer<Int>()
        let period = 1.0 / 120
        var rng = SeededRandom(seed: 3)
        // A jittery motion first, so that there is a wait to be held for.
        var refresh = 0
        var pushed = 0
        while refresh < 600 {
            let run = 0.004 + Double(refresh) * period
            while true {
                let capture = Double(pushed) * period
                let ready = capture + 0.003 + rng.unit() * 0.012
                if ready > run { break }
                pacer.push(pushed, capture: capture, ready: ready)
                pushed += 1
            }
            _ = pacer.take(grid: run + 0.012, now: run, period: period)
            refresh += 1
        }
        XCTAssertGreaterThan(pacer.currentWait, 0.006)
        var t = 0.004 + Double(refresh) * period
        while pacer.take(grid: t + 0.012, now: t, period: period) != nil { t += period }

        // A key is pressed a second later.
        t += 1
        let capture = Double(pushed) * period + 1
        pacer.push(9001, capture: capture, ready: t + 0.0001)
        let echo = pacer.take(grid: t + 0.001 + 0.012, now: t + 0.001, period: period)
        XCTAssertEqual(echo?.payload, 9001)
        XCTAssertEqual(echo?.paced, false)

        // Then the picture is re-encoded to sharpen it.
        pacer.push(9002, capture: capture + 0.2, ready: t + 0.2, still: true)
        let still = pacer.take(grid: t + 0.201 + 0.012, now: t + 0.201, period: period)
        XCTAssertEqual(still?.payload, 9002)
        XCTAssertEqual(still?.still, true)
    }

    /// Nobody asks for frames while the window is hidden: the newest is kept, the pile does not grow,
    /// and the pause is not mistaken for a slow network.
    func testHiddenWindowKeepsOnlyRecentFrames() {
        var pacer = FramePacer<Int>()
        let period = 1.0 / 120
        for i in 0..<240 {
            let t = Double(i) * period
            pacer.push(i, capture: t + 50, ready: t + 0.004)
            _ = pacer.take(grid: t + 0.016, now: t + 0.0045, period: period)
        }
        let waitBefore = pacer.currentWait
        for i in 240..<600 { pacer.push(i, capture: Double(i) * period + 50, ready: Double(i) * period + 0.004) }
        let t = 600 * period
        let shown = pacer.take(grid: t + 0.016, now: t + 0.0045, period: period)
        XCTAssertEqual(shown?.payload, 599)
        XCTAssertNil(pacer.take(grid: t + period + 0.016, now: t + period + 0.0045, period: period))
        XCTAssertEqual(pacer.currentWait, waitBefore, accuracy: 0.003)
    }
}
