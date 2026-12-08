import CoreVideo
import XCTest
@testable import RemoteMacKit

final class AudioJitterBufferTests: XCTestCase {
    /// Feeds a sine wave in 5 ms packets at `producerRate` while a device pulls 512-frame
    /// buffers at 48 kHz, and returns the output plus buffer stats.
    private func run(seconds: Double, producerRate: Double, lossEvery: Int? = nil) -> (out: [Float], stats: AudioJitterBuffer.Stats) {
        let jb = AudioJitterBuffer(channels: 1, targetMs: 30)
        var out: [Float] = []
        var phase = 0.0
        var seq: UInt32 = 0
        var produced = 0.0 // producer time in seconds
        var packet = [Float](repeating: 0, count: 240)
        var block = [Float](repeating: 0, count: 512)
        let pulls = Int(seconds * 48_000 / 512)
        for p in 0..<pulls {
            let deviceTime = Double(p) * 512 / 48_000
            // Producer emits a packet every 240 frames of *its* clock.
            while produced <= deviceTime {
                for i in 0..<240 {
                    packet[i] = Float(sin(phase))
                    phase += 2 * .pi * 440 / 48_000
                }
                if lossEvery == nil || Int(seq) % lossEvery! != lossEvery! - 1 {
                    packet.withUnsafeBufferPointer { jb.push(seq: seq, float: $0.baseAddress!, frames: 240) }
                }
                seq += 1
                produced += 240 / producerRate
            }
            block.withUnsafeMutableBufferPointer { jb.pull(into: $0.baseAddress!, frames: 512) }
            out += block
        }
        return (out, jb.stats)
    }

    /// Largest sample-to-sample jump after start-up. A clean 440 Hz sine at 48 kHz moves at most ~0.058 per sample.
    private func maxStep(_ x: [Float], from: Int) -> Float {
        var m: Float = 0
        for i in max(1, from)..<x.count { m = max(m, abs(x[i] - x[i - 1])) }
        return m
    }

    func testSteadyStreamPlaysCleanly() {
        let r = run(seconds: 10, producerRate: 48_000)
        XCTAssertEqual(r.stats.underruns, 0)
        XCTAssertEqual(r.stats.overflows, 0)
        XCTAssertLessThan(maxStep(r.out, from: 9600), 0.07)
        XCTAssertEqual(r.stats.bufferedMs, 30, accuracy: 12)
    }

    func testFastProducerClockIsAbsorbedWithoutGlitches() {
        // Sender's crystal runs 0.1% fast: without correction the buffer would grow 1 ms every second.
        let r = run(seconds: 60, producerRate: 48_048)
        XCTAssertEqual(r.stats.underruns, 0)
        XCTAssertEqual(r.stats.overflows, 0, "drift must be handled by rate adjustment, not by dropping audio")
        XCTAssertLessThan(r.stats.bufferedMs, 60)
        XCTAssertLessThan(maxStep(r.out, from: 9600), 0.07)
    }

    func testSlowProducerClockIsAbsorbedWithoutGlitches() {
        let r = run(seconds: 60, producerRate: 47_952)
        XCTAssertEqual(r.stats.underruns, 0)
        XCTAssertGreaterThan(r.stats.bufferedMs, 8)
        XCTAssertLessThan(maxStep(r.out, from: 9600), 0.07)
    }

    func testPacketLossKeepsTimelineAndCountsLoss() {
        let r = run(seconds: 5, producerRate: 48_000, lossEvery: 50)
        XCTAssertGreaterThan(r.stats.lostPackets, 10)
        XCTAssertEqual(r.stats.underruns, 0, "a lost packet is replaced by silence, not an underrun")
        XCTAssertEqual(r.stats.bufferedMs, 30, accuracy: 12)
    }

    func testRecoversAfterProducerStops() {
        let jb = AudioJitterBuffer(channels: 2, targetMs: 20)
        var packet = [Float](repeating: 0.5, count: 480)
        var block = [Float](repeating: 1, count: 1024)
        for s in UInt32(0)..<10 { packet.withUnsafeBufferPointer { jb.push(seq: s, float: $0.baseAddress!, frames: 240) } }
        for _ in 0..<20 { block.withUnsafeMutableBufferPointer { jb.pull(into: $0.baseAddress!, frames: 512) } }
        XCTAssertEqual(block.allSatisfy { $0 == 0 }, true, "silence once drained")
        XCTAssertEqual(jb.stats.underruns, 1)
        // Old/duplicate sequence numbers are ignored; fresh ones restart playback.
        packet.withUnsafeBufferPointer { jb.push(seq: 3, float: $0.baseAddress!, frames: 240) }
        XCTAssertEqual(jb.stats.bufferedMs, 0)
        for s in UInt32(10)..<30 { packet.withUnsafeBufferPointer { jb.push(seq: s, float: $0.baseAddress!, frames: 240) } }
        block.withUnsafeMutableBufferPointer { jb.pull(into: $0.baseAddress!, frames: 512) }
        XCTAssertEqual(block[0], 0.5)
    }

    func testOverflowWhenConsumerStallsKeepsNewestAudio() {
        let jb = AudioJitterBuffer(channels: 1, targetMs: 30)
        var packet = [Float](repeating: 0, count: 240)
        for s in UInt32(0)..<400 { // 2 s into a 1 s buffer
            for i in 0..<240 { packet[i] = Float(s) }
            packet.withUnsafeBufferPointer { jb.push(seq: s, float: $0.baseAddress!, frames: 240) }
        }
        XCTAssertGreaterThan(jb.stats.overflows, 0)
        var block = [Float](repeating: 0, count: 240)
        block.withUnsafeMutableBufferPointer { jb.pull(into: $0.baseAddress!, frames: 240) }
        XCTAssertGreaterThan(block[0], 190, "should resume near the live edge, not a second behind")
    }

    func testInt16RoundTripThroughPacketizer() {
        let packetizer = PCMPacketizer(channels: 2)
        let jb = AudioJitterBuffer(channels: 2, targetMs: 20) // exactly what we push, so no rate correction kicks in
        var seq: UInt32 = 0
        var stamps: [UInt32] = []
        packetizer.onPacket = { data, ts in
            XCTAssertEqual(data.count, 240 * 2 * 2)
            stamps.append(ts)
            jb.push(seq: seq, int16: data)
            seq += 1
        }
        var input = [Float](repeating: 0, count: 1000 * 2)
        for f in 0..<1000 {
            input[f * 2] = Float(f) / 1000
            input[f * 2 + 1] = -Float(f) / 1000
        }
        // Odd-sized appends must still produce exact 240-frame packets.
        var offset = 0
        for chunk in [100, 333, 7, 560] {
            input.withUnsafeBufferPointer { packetizer.append(interleaved: $0.baseAddress! + offset * 2, frames: chunk) }
            offset += chunk
        }
        XCTAssertEqual(stamps, [0, 240, 480, 720])
        var out = [Float](repeating: 9, count: 960 * 2)
        out.withUnsafeMutableBufferPointer { jb.pull(into: $0.baseAddress!, frames: 900) }
        for f in stride(from: 0, to: 900, by: 37) {
            XCTAssertEqual(out[f * 2], Float(f) / 1000, accuracy: 0.0001)
            XCTAssertEqual(out[f * 2 + 1], -Float(f) / 1000, accuracy: 0.0001)
        }
    }

    func testPlanarDownmixToMono() {
        let p = PCMPacketizer(channels: 1, framesPerPacket: 4)
        var packets: [Data] = []
        p.onPacket = { d, _ in packets.append(d) }
        let l: [Float] = [1, 1, 0, 0], r: [Float] = [0, 1, 0, -1]
        l.withUnsafeBufferPointer { lp in r.withUnsafeBufferPointer { rp in p.append(planar: [lp.baseAddress!, rp.baseAddress!], frames: 4) } }
        let samples = packets[0].withUnsafeBytes { Array($0.bindMemory(to: Int16.self)) }
        XCTAssertEqual(samples, [16384, 32767, 0, -16384])
    }
}

final class VideoCodecTests: XCTestCase {
    private func makeBuffer(_ w: Int, _ h: Int, seed: Int) -> CVPixelBuffer {
        var pb: CVPixelBuffer?
        CVPixelBufferCreate(nil, w, h, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange, [kCVPixelBufferIOSurfacePropertiesKey: [:] as CFDictionary] as CFDictionary, &pb)
        let b = pb!
        CVPixelBufferLockBaseAddress(b, [])
        for plane in 0..<2 {
            let base = CVPixelBufferGetBaseAddressOfPlane(b, plane)!.assumingMemoryBound(to: UInt8.self)
            let bpr = CVPixelBufferGetBytesPerRowOfPlane(b, plane)
            for y in 0..<CVPixelBufferGetHeightOfPlane(b, plane) {
                for x in 0..<bpr { base[y * bpr + x] = plane == 0 ? UInt8(truncatingIfNeeded: (x / 16 + y / 16 + seed) * 40) : 128 }
            }
        }
        CVPixelBufferUnlockBaseAddress(b, [])
        return b
    }

    private func roundTrip(codec: VideoCodec, chroma444: Bool, width: Int = 1280, height: Int = 720) throws -> (frames: [DecodedFrame], encoded: [EncodedFrame], encoder444: Bool) {
        let encoder = try VideoEncoder(settings: EncoderSettings(width: width, height: height, fps: 60, bitrate: 8_000_000, codec: codec, chroma444: chroma444))
        let decoder = VideoDecoder()
        let lock = NSLock()
        var decoded: [DecodedFrame] = []
        var encoded: [EncodedFrame] = []
        let done = expectation(description: "decoded")
        done.expectedFulfillmentCount = 30
        decoder.onDecoded = { f in
            lock.lock(); decoded.append(f); lock.unlock()
            done.fulfill()
        }
        decoder.onFailure = { XCTFail("decoder failure") }
        let decodeQueue = DispatchQueue(label: "t.decode")
        encoder.onEncoded = { f in
            lock.lock(); encoded.append(f); lock.unlock()
            decodeQueue.async { decoder.decode(f.payload) }
        }
        for i in 0..<30 {
            if i == 20 { encoder.requestKeyframe() }
            XCTAssertTrue(encoder.encode(makeBuffer(width, height, seed: i), captureTimeMicros: UInt64(1_000_000 + i * 16_667)))
            usleep(4_000)
        }
        wait(for: [done], timeout: 10)
        lock.lock()
        defer { lock.unlock() }
        return (decoded, encoded, encoder.chroma444)
    }

    func testHEVCRoundTripKeepsOrderTimestampsAndSize() throws {
        let r = try roundTrip(codec: .hevc, chroma444: false)
        XCTAssertEqual(r.frames.map(\.captureTimeMicros), (0..<30).map { UInt64(1_000_000 + $0 * 16_667) })
        XCTAssertEqual(CVPixelBufferGetWidth(r.frames[0].pixelBuffer), 1280)
        XCTAssertEqual(CVPixelBufferGetHeight(r.frames[0].pixelBuffer), 720)
        // Exactly the first frame and the requested one are keyframes: no periodic IDRs.
        XCTAssertEqual(r.encoded.enumerated().filter { $0.element.keyframe }.map(\.offset), [0, 20])
    }

    func testH264RoundTrip() throws {
        let r = try roundTrip(codec: .h264, chroma444: false)
        XCTAssertEqual(r.frames.count, 30)
        XCTAssertEqual(r.encoded.enumerated().filter { $0.element.keyframe }.map(\.offset), [0, 20])
    }

    func testChroma444DecodesToFullChromaWhenSupported() throws {
        let r = try roundTrip(codec: .hevc, chroma444: true)
        XCTAssertEqual(r.frames.count, 30)
        try XCTSkipUnless(r.encoder444, "hardware encoder on this Mac does not offer 4:4:4")
        let format = CVPixelBufferGetPixelFormatType(r.frames[0].pixelBuffer)
        let full: Set<OSType> = [kCVPixelFormatType_444YpCbCr8BiPlanarVideoRange, kCVPixelFormatType_444YpCbCr8BiPlanarFullRange,
                                 kCVPixelFormatType_444YpCbCr10BiPlanarVideoRange, kCVPixelFormatType_444YpCbCr10BiPlanarFullRange]
        // The hardware decoder may hand back its compressed surface formats ('&8f4', '&8v4', '&xv4'…),
        // whose last character is the chroma layout: 0 = 4:2:0, 2 = 4:2:2, 4 = 4:4:4.
        let compressed444 = UInt8(format >> 24) == UInt8(ascii: "&") && UInt8(format & 0xFF) == UInt8(ascii: "4")
        XCTAssertTrue(full.contains(format) || compressed444, "decoded format \(format) is chroma-subsampled")
    }

    func testStillFramesAreMarkedAllTheWayThroughAndRepeatedTimestampsAreAccepted() throws {
        let encoder = try VideoEncoder(settings: EncoderSettings(width: 640, height: 360, fps: 60, bitrate: 2_000_000))
        let decoder = VideoDecoder()
        let lock = NSLock()
        var encoded: [EncodedFrame] = []
        var decoded: [DecodedFrame] = []
        let done = expectation(description: "decoded")
        done.expectedFulfillmentCount = 8
        decoder.onDecoded = { f in
            lock.lock(); decoded.append(f); lock.unlock()
            done.fulfill()
        }
        decoder.onFailure = { XCTFail("decoder failure") }
        encoder.onDropped = { XCTFail("encoder dropped a frame") }
        let decodeQueue = DispatchQueue(label: "t.decode")
        encoder.onEncoded = { f in
            lock.lock(); encoded.append(f); lock.unlock()
            decodeQueue.async { decoder.decode(f.payload) }
        }
        // What the host does: a captured frame, the same frame again because the encoder was busy (same
        // capture time, which the encoder must not reject as going backwards), then re-encodes of the
        // picture while nothing moves.
        let picture = makeBuffer(640, 360, seed: 3)
        let times: [UInt64] = [7_000_000, 7_000_000, 7_100_000, 7_130_000, 7_160_000, 7_190_000, 7_220_000, 7_250_000]
        for (i, time) in times.enumerated() {
            XCTAssertTrue(encoder.encode(picture, captureTimeMicros: time, still: i >= 2))
            usleep(8_000)
        }
        wait(for: [done], timeout: 10)
        lock.lock()
        defer { lock.unlock() }
        let expected = times.indices.map { $0 >= 2 }
        XCTAssertEqual(encoded.map(\.still), expected)
        XCTAssertEqual(encoded.map { VideoFrameInfo.isStill($0.payload) }, expected)
        XCTAssertEqual(decoded.map(\.still), expected)
        XCTAssertEqual(decoded.map(\.captureTimeMicros), times, "the header carries the true capture time")
        XCTAssertEqual(encoded.filter(\.keyframe).count, 1)
        XCTAssertFalse(VideoFrameInfo.isStill(Data()))
    }

    func testDecoderReportsFailureForDeltaBeforeKeyframeAndGarbage() throws {
        let encoder = try VideoEncoder(settings: EncoderSettings(width: 640, height: 360, fps: 60, bitrate: 2_000_000))
        var payloads: [EncodedFrame] = []
        let lock = NSLock()
        let got = expectation(description: "encoded")
        got.expectedFulfillmentCount = 3
        encoder.onEncoded = { f in lock.lock(); payloads.append(f); lock.unlock(); got.fulfill() }
        for i in 0..<3 {
            encoder.encode(makeBuffer(640, 360, seed: i), captureTimeMicros: UInt64(i))
            usleep(10_000)
        }
        wait(for: [got], timeout: 5)
        let decoder = VideoDecoder()
        var failures = 0
        decoder.onFailure = { failures += 1 }
        decoder.decode(payloads[1].payload) // delta with no keyframe seen
        XCTAssertEqual(failures, 1)
        decoder.decode(Data([1, 2, 3]))
        decoder.decode(Data())
        decoder.decode(payloads[0].payload.prefix(20)) // keyframe header cut off inside the parameter sets
        XCTAssertEqual(failures, 4)
        // And it still works once a real keyframe shows up.
        let ok = expectation(description: "decoded")
        decoder.onDecoded = { _ in ok.fulfill() }
        decoder.decode(payloads[0].payload)
        wait(for: [ok], timeout: 5)
    }

    func testBitrateControllerBacksOffFastAndProbesGentlyPastTheRateThatHurt() {
        var c = BitrateController(start: 30_000_000, minimum: 2_000_000, maximum: 40_000_000)
        XCTAssertNil(c.update(lossFraction: 0.01, excessDelayMs: 20, now: 0), "neither congested nor clear: hold")
        XCTAssertEqual(c.update(lossFraction: 0.06, excessDelayMs: 0, now: 1), 24_000_000)
        XCTAssertNil(c.update(lossFraction: 0.06, excessDelayMs: 0, now: 1.2), "one cut per reaction time")
        XCTAssertEqual(c.update(lossFraction: 0, excessDelayMs: 200, now: 2), 14_400_000, "heavy queueing cuts harder")
        XCTAssertNil(c.update(lossFraction: 0, excessDelayMs: 0, now: 3), "wait before probing up again")
        // The path last showed trouble at 24 Mbps. Once clear: quickly back to just under that, a pause
        // there, then small steps past it.
        let knee = 24_000_000.0
        var steps: [(time: Double, from: Int, to: Int)] = []
        var t = 4.5
        var last = c.current
        while c.current < 40_000_000, t < 200 {
            if let n = c.update(lossFraction: 0, excessDelayMs: 1, now: t) {
                XCTAssertGreaterThan(n, last)
                steps.append((t, last, n))
                last = n
            }
            t += 0.2
        }
        XCTAssertEqual(c.current, 40_000_000)
        for step in steps {
            if Double(step.from) < knee * 0.85 {
                XCTAssertLessThan(Double(step.to), Double(step.from) * 1.15 + 250_001)
            } else {
                XCTAssertGreaterThan(step.time, 12, "sits below the rate that hurt for a while before trying it again")
                XCTAssertLessThan(Double(step.to), Double(step.from) * 1.02 + 50_001, "and then only creeps past it")
            }
        }
        let backNearKnee = try! XCTUnwrap(steps.first { Double($0.to) >= knee * 0.85 })
        XCTAssertLessThan(backNearKnee.time, 7, "most of the lost rate is back within seconds")
        XCTAssertGreaterThan(steps.filter { Double($0.from) >= knee * 0.85 }.count, 10)
        for i in 0..<100 { _ = c.update(lossFraction: 0.5, excessDelayMs: 500, now: 300 + Double(i)) }
        XCTAssertEqual(c.current, 2_000_000)
    }

    func testBitrateControllerRampsQuicklyOnAClearPathAndForgetsOldTrouble() {
        // A new session on a good link: from the cautious start to a 100 Mbps ceiling in a few seconds.
        var c = BitrateController(start: 20_000_000, minimum: 2_000_000, maximum: 100_000_000)
        var t = 0.0
        while c.current < 100_000_000, t < 60 {
            _ = c.update(lossFraction: 0, excessDelayMs: 2, now: t)
            t += 0.26
        }
        XCTAssertLessThan(t, 8)
        // One bad moment…
        XCTAssertEqual(c.update(lossFraction: 0.05, excessDelayMs: 0, now: 100), 80_000_000)
        // …holds it near 100 Mbps for a while, but a minute later it says nothing about the path any more.
        XCTAssertNil(c.update(lossFraction: 0, excessDelayMs: 2, now: 101), "too soon after the cut")
        t = 170
        var increases: [Double] = []
        var last = c.current
        while c.current < 100_000_000, t < 200 {
            if let n = c.update(lossFraction: 0, excessDelayMs: 2, now: t) {
                increases.append(Double(n) / Double(last))
                last = n
            }
            t += 0.26
        }
        XCTAssertEqual(c.current, 100_000_000)
        XCTAssertLessThan(t, 172, "old trouble is forgotten: full-size steps again")
        XCTAssertGreaterThan(try! XCTUnwrap(increases.first), 1.1)
        // A lower ceiling (smaller picture, viewer setting) takes effect at once.
        c.setMaximum(30_000_000)
        XCTAssertEqual(c.current, 30_000_000)
    }

    func testDelayEstimatorMeasuresQueueingAboveBaseline() {
        var e = DelayEstimator(windowSeconds: 10)
        for i in 0..<200 { e.add(transitMs: 12 + Double(i % 3), now: Double(i) * 0.016) }
        XCTAssertLessThan(e.excessMs, 3)
        XCTAssertEqual(e.baselineMs, 12, accuracy: 0.01)
        for i in 200..<300 { e.add(transitMs: 80, now: Double(i) * 0.016) }
        XCTAssertGreaterThan(e.excessMs, 50)
    }
}

final class PlayoutSchedulerTests: XCTestCase {
    /// Deterministic pseudo-random jitter in 0..<1.
    private func noise(_ i: Int) -> Double { Double((i &* 2654435761) % 1000) / 1000 }

    func testEvenCadenceFromJitteryArrivals() {
        var s = PlayoutScheduler()
        let period = 1.0 / 60
        let clockOffset = 12_345.678 // the two Macs' clocks are unrelated
        var targets: [Double] = []
        var late = 0
        for i in 0..<600 {
            let capture = Double(i) * period
            let arrival = capture + clockOffset + 0.008 + noise(i) * 0.004 // 8–12 ms transit
            let t = s.schedule(capture: capture, arrival: arrival)
            XCTAssertGreaterThanOrEqual(t, arrival)
            if i >= 120 {
                targets.append(t)
                if t == arrival { late += 1 }
            }
        }
        let gaps = zip(targets.dropFirst(), targets).map { $0 - $1 }
        let worst = gaps.map { abs($0 - period) }.max()!
        XCTAssertLessThan(worst, 0.0006, "frames should be scheduled at the capture cadence")
        XCTAssertEqual(late, 0)
        // Covers the 4 ms of jitter with about that much delay, not tens of ms.
        XCTAssertGreaterThan(s.currentDelay, 0.003)
        XCTAssertLessThan(s.currentDelay, 0.007)
    }

    func testNoJitterAddsAlmostNoDelay() {
        var s = PlayoutScheduler()
        for i in 0..<300 {
            let capture = Double(i) / 60
            let t = s.schedule(capture: capture, arrival: capture + 0.010)
            XCTAssertLessThan(t - (capture + 0.010), 0.002)
        }
        XCTAssertLessThan(s.currentDelay, 0.002)
    }

    func testSlowStartDoesNotInflateDelay() {
        var s = PlayoutScheduler()
        var worstAfterStart = 0.0
        for i in 0..<240 {
            let capture = Double(i) / 60
            // The first frames (a big keyframe, queues filling) take far longer than the rest.
            let startup = i < 20 ? 0.120 - Double(i) * 0.006 : 0
            let arrival = capture + 0.009 + startup + noise(i) * 0.002
            let t = s.schedule(capture: capture, arrival: arrival)
            // Settled within a second of the stream starting.
            if i >= 60 { worstAfterStart = max(worstAfterStart, t - arrival) }
        }
        XCTAssertLessThan(worstAfterStart, 0.006, "start-up stragglers must not hold the delay up")
    }

    func testDelayIsCappedAndOrderPreserved() {
        var s = PlayoutScheduler()
        var last = -Double.infinity
        for i in 0..<400 {
            let capture = Double(i) / 60
            let spike = i % 50 == 0 ? 0.300 : 0 // occasional huge stall
            let t = s.schedule(capture: capture, arrival: capture + 0.010 + spike + noise(i) * 0.002)
            XCTAssertGreaterThan(t, last)
            last = t
            XCTAssertLessThanOrEqual(s.currentDelay, s.maxDelay + 1e-9)
        }
        XCTAssertLessThan(s.currentDelay, 0.006, "rare stalls are not worth delaying every frame for")
    }

    func testAdaptsToASustainedLatencyShift() {
        var s = PlayoutScheduler()
        var worstAtEnd = 0.0
        for i in 0..<900 {
            let capture = Double(i) / 60
            let shift = i >= 300 ? 0.120 : 0 // the path got 120 ms slower and stayed that way
            let arrival = capture + 0.010 + shift + noise(i) * 0.002
            let t = s.schedule(capture: capture, arrival: arrival)
            if i >= 700 { worstAtEnd = max(worstAtEnd, t - arrival) }
        }
        XCTAssertLessThan(worstAtEnd, 0.006, "after re-converging the added delay should be small again")
        XCTAssertLessThan(s.currentDelay, 0.006)
    }

    func testClockDriftIsFollowed() {
        var s = PlayoutScheduler()
        var worst = 0.0
        for i in 0..<(60 * 120) { // two minutes, sender clock 200 ppm slow
            let capture = Double(i) / 60
            let arrival = capture * 1.0002 + 0.010 + noise(i) * 0.002
            let t = s.schedule(capture: capture, arrival: arrival)
            if i > 600 { worst = max(worst, t - arrival) }
        }
        XCTAssertLessThan(worst, 0.008)
    }

    func testSparseUpdatesDoNotInflateTheDelayForLaterMotion() {
        var s = PlayoutScheduler()
        var t = 0.0
        // A spinner: one frame every 120 ms, each slow and erratic to arrive (10–35 ms).
        for i in 0..<100 {
            let arrival = t + 0.010 + noise(i) * 0.025
            XCTAssertEqual(s.schedule(capture: t, arrival: arrival), arrival, accuracy: 1e-9, "sparse updates are shown at once")
            t += 0.120
        }
        // Then smooth scrolling starts, with little jitter.
        var worst = 0.0
        for i in 0..<120 {
            let arrival = t + 0.008 + noise(i) * 0.002
            let shown = s.schedule(capture: t, arrival: arrival)
            if i >= 2 { worst = max(worst, shown - arrival) }
            t += 1.0 / 60
        }
        XCTAssertLessThan(worst, 0.005, "motion should only be delayed by its own jitter")
    }

    func testStillFramesAreShownAtOnceAndTeachNothing() {
        var s = PlayoutScheduler()
        for i in 0..<240 {
            let capture = Double(i) / 60
            _ = s.schedule(capture: capture, arrival: capture + 0.008 + noise(i) * 0.006)
        }
        let delay = s.currentDelay
        XCTAssertGreaterThan(delay, 0.003)
        // The picture stops moving and the host re-encodes it to sharpen it: 30 ms apart, like motion at
        // 33 fps, and slow to arrive — but each is shown the moment it is ready.
        var t = 4.2
        for k in 0..<25 {
            let arrival = t + 0.030 + noise(k) * 0.02
            XCTAssertEqual(s.schedule(capture: t, arrival: arrival, still: true), arrival, accuracy: 1e-9)
            t += 0.030
        }
        XCTAssertEqual(s.currentDelay, delay, accuracy: 1e-9, "re-encodes of a still say nothing about jitter in motion")
        // The first real frame after them is an isolated update, not the continuation of a motion.
        let arrival = t + 0.009
        XCTAssertEqual(s.schedule(capture: t, arrival: arrival), arrival, accuracy: 1e-9)
        // And when motion resumes it is paced as before.
        var worst = 0.0
        for i in 1..<120 {
            let capture = t + Double(i) / 60
            let ready = capture + 0.008 + noise(i) * 0.006
            let shown = s.schedule(capture: capture, arrival: ready)
            XCTAssertGreaterThanOrEqual(shown, ready)
            worst = max(worst, shown - ready)
        }
        XCTAssertLessThan(worst, 0.012)
    }

    func testIsolatedUpdatesAreShownImmediately() {
        var s = PlayoutScheduler()
        // Warm up with jittery motion so there is a delay to skip.
        for i in 0..<240 {
            let capture = Double(i) / 60
            _ = s.schedule(capture: capture, arrival: capture + 0.008 + noise(i) * 0.006)
        }
        XCTAssertGreaterThan(s.currentDelay, 0.003)
        // Then single frames half a second apart, like typing.
        for k in 0..<10 {
            let capture = 10 + Double(k) * 0.5
            let arrival = capture + 0.008
            XCTAssertEqual(s.schedule(capture: capture, arrival: arrival), arrival, accuracy: 1e-9)
        }
    }
}
