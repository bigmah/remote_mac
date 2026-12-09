import Network
import XCTest
@testable import RemoteMacKit

private func frame(_ id: Int, size: Int) -> Data {
    Data((0..<size).map { UInt8(truncatingIfNeeded: $0 &* 31 &+ id) })
}

final class FrameAssemblerTests: XCTestCase {
    private func packets(_ id: UInt32, size: Int, key: Bool = false) -> [Data] {
        VideoPacketizer.packetize(frame: frame(Int(id), size: size), frameID: id, keyframe: key, maxPayload: 100)
    }

    func testInOrderDelivery() {
        let a = FrameAssembler()
        var delivered: [UInt32] = []
        var t = 0.0
        for id in UInt32(0)..<20 {
            for p in packets(id, size: 950, key: id == 0) {
                a.ingest(p, now: t)
                t += 0.0001
            }
            let out = a.process(now: t)
            XCTAssertTrue(out.nacks.isEmpty)
            XCTAssertFalse(out.needKeyframe)
            for f in out.frames {
                XCTAssertEqual(f.data, frame(Int(f.id), size: 950))
                delivered.append(f.id)
            }
            t += 0.016
        }
        XCTAssertEqual(delivered, Array(0..<20))
    }

    func testEmptyAndSinglePacketFrames() {
        let a = FrameAssembler()
        a.ingest(VideoPacketizer.packetize(frame: Data([1, 2, 3]), frameID: 0, keyframe: true)[0], now: 0)
        a.ingest(VideoPacketizer.packetize(frame: Data(), frameID: 1, keyframe: false)[0], now: 0)
        let out = a.process(now: 0)
        XCTAssertEqual(out.frames.map(\.data), [Data([1, 2, 3]), Data()])
    }

    func testDeltaFramesBeforeFirstKeyframeAreNotDelivered() {
        let a = FrameAssembler()
        for p in packets(5, size: 300) { a.ingest(p, now: 0) }
        let out = a.process(now: 0)
        XCTAssertTrue(out.frames.isEmpty)
        XCTAssertTrue(out.needKeyframe)
        // The keyframe request is rate limited.
        XCTAssertFalse(a.process(now: 0.01).needKeyframe)
        XCTAssertTrue(a.process(now: 1.0).needKeyframe)
        for p in packets(9, size: 300, key: true) { a.ingest(p, now: 1.0) }
        XCTAssertEqual(a.process(now: 1.0).frames.map(\.id), [9])
    }

    func testNoKeyframeRequestWhileFirstKeyframeIsArriving() {
        let a = FrameAssembler()
        let key = packets(0, size: 5000, key: true)
        var t = 0.0
        for p in key.dropLast() {
            a.ingest(p, now: t)
            XCTAssertFalse(a.process(now: t).needKeyframe)
            t += 0.0002
        }
        a.ingest(key.last!, now: t)
        XCTAssertEqual(a.process(now: t).frames.count, 1)
    }

    func testLostFragmentIsNackedOnceNewerFrameArrivesAndRepaired() {
        let a = FrameAssembler()
        for p in packets(0, size: 300, key: true) { a.ingest(p, now: 0) }
        _ = a.process(now: 0)
        let f1 = packets(1, size: 950) // 10 fragments
        for (i, p) in f1.enumerated() where i != 4 { a.ingest(p, now: 0.016) }
        // Nothing newer yet and the frame only just went quiet: no NACK.
        XCTAssertTrue(a.process(now: 0.017).nacks.isEmpty)
        for p in packets(2, size: 300) { a.ingest(p, now: 0.018) }
        let out = a.process(now: 0.018)
        XCTAssertEqual(out.nacks, [NackEntry(frameID: 1, indices: [4])])
        XCTAssertTrue(out.frames.isEmpty, "frame 2 must wait for frame 1")
        // Not re-requested before the NACK interval has elapsed.
        XCTAssertTrue(a.process(now: 0.020).nacks.isEmpty)
        XCTAssertEqual(a.process(now: 0.040).nacks, [NackEntry(frameID: 1, indices: [4])])
        a.ingest(f1[4], now: 0.041)
        XCTAssertEqual(a.process(now: 0.041).frames.map(\.id), [1, 2])
        XCTAssertEqual(a.stats.packetsNacked, 1)
    }

    func testTailLossIsNackedAfterQuietPeriod() {
        let a = FrameAssembler()
        for p in packets(0, size: 950, key: true).dropLast(2) { a.ingest(p, now: 0) }
        XCTAssertTrue(a.process(now: 0.002).nacks.isEmpty)
        XCTAssertEqual(a.process(now: 0.010).nacks, [NackEntry(frameID: 0, indices: [8, 9])])
    }

    func testHoleFarBehindNewestFragmentIsNackedWhileFrameStillArrives() {
        let a = FrameAssembler()
        let big = packets(0, size: 4000, key: true) // 40 fragments
        var t = 0.0
        var nacks: [NackEntry] = []
        for (i, p) in big.enumerated() where i != 3 {
            a.ingest(p, now: t)
            nacks += a.process(now: t).nacks
            t += 0.0001
            if i == 20 { break }
        }
        XCTAssertEqual(nacks, [NackEntry(frameID: 0, indices: [3])])
    }

    func testWhollyLostFrameIsRequestedInFull() {
        let a = FrameAssembler()
        for p in packets(0, size: 300, key: true) { a.ingest(p, now: 0) }
        _ = a.process(now: 0)
        for p in packets(2, size: 300) { a.ingest(p, now: 0.032) }
        XCTAssertEqual(a.process(now: 0.032).nacks, [NackEntry(frameID: 1, indices: [])])
        for p in packets(1, size: 300) { a.ingest(p, now: 0.036) }
        XCTAssertEqual(a.process(now: 0.036).frames.map(\.id), [1, 2])
    }

    func testHeartbeatRevealsLostFinalFrameAfterGracePeriod() {
        let a = FrameAssembler()
        for p in packets(0, size: 300, key: true) { a.ingest(p, now: 0) }
        _ = a.process(now: 0)
        a.noteSenderLatestFrame(1) // frame 1 was sent but nothing of it arrived, and nothing follows
        XCTAssertTrue(a.process(now: 0.100).nacks.isEmpty, "may still be in flight")
        XCTAssertEqual(a.process(now: 0.130).nacks, [NackEntry(frameID: 1, indices: [])])
    }

    func testGivesUpAndResynchronisesOnKeyframe() {
        let a = FrameAssembler()
        for p in packets(0, size: 300, key: true) { a.ingest(p, now: 0) }
        _ = a.process(now: 0)
        var t = 0.016
        var asked = false
        for id in UInt32(2)..<40 { // frame 1 never arrives
            for p in packets(id, size: 300) { a.ingest(p, now: t) }
            let out = a.process(now: t)
            XCTAssertTrue(out.frames.isEmpty)
            if out.needKeyframe { asked = true; break }
            t += 0.016
        }
        XCTAssertTrue(asked)
        XCTAssertLessThan(t, 0.45)
        for p in packets(50, size: 300, key: true) { a.ingest(p, now: t) }
        for p in packets(51, size: 300) { a.ingest(p, now: t) }
        XCTAssertEqual(a.process(now: t).frames.map(\.id), [50, 51])
    }

    func testCompleteKeyframeSkipsPastStalledFrames() {
        let a = FrameAssembler()
        for p in packets(0, size: 300, key: true) { a.ingest(p, now: 0) }
        _ = a.process(now: 0)
        for p in packets(2, size: 300) { a.ingest(p, now: 0.02) } // 1 missing
        for p in packets(3, size: 300, key: true) { a.ingest(p, now: 0.03) }
        let out = a.process(now: 0.03)
        XCTAssertEqual(out.frames.map(\.id), [3])
        XCTAssertFalse(out.needKeyframe)
    }

    func testDuplicatesAndLatePacketsAreHarmless() {
        let a = FrameAssembler()
        let k = packets(0, size: 500, key: true)
        for p in k + k { a.ingest(p, now: 0) }
        XCTAssertEqual(a.process(now: 0).frames.count, 1)
        for p in k { a.ingest(p, now: 0.1) } // late retransmits
        let out = a.process(now: 0.1)
        XCTAssertTrue(out.frames.isEmpty && out.nacks.isEmpty && !out.needKeyframe)
        // Garbage must not crash or corrupt state.
        a.ingest(Data([1, 0, 0]), now: 0.1)
        a.ingest(Data([1, 0, 0, 0, 0, 9, 0, 5, 0, 2, 1]), now: 0.1) // index >= count
        XCTAssertTrue(a.process(now: 0.1).frames.isEmpty)
    }
}

final class MediaTransportTests: XCTestCase {
    private func makePair(_ impairment: LoopbackLink.Impairment) -> (host: MediaTransport, viewer: MediaTransport, link: (a: LoopbackLink, b: LoopbackLink)) {
        let cn = Handshake.randomNonce(), hn = Handshake.randomNonce()
        let hk = SessionKeys.derive(accessKey: "ABCDE-FGHJK-LMNPQ-RSTUV", clientNonce: cn, hostNonce: hn, role: .host)
        let ck = SessionKeys.derive(accessKey: "ABCDE-FGHJK-LMNPQ-RSTUV", clientNonce: cn, hostNonce: hn, role: .client)
        let qa = DispatchQueue(label: "t.host"), qb = DispatchQueue(label: "t.viewer")
        let link = LoopbackLink.pair(queueA: qa, queueB: qb, impairment: impairment)
        return (MediaTransport(link: link.a, keys: hk, queue: qa), MediaTransport(link: link.b, keys: ck, queue: qb), link)
    }

    /// Streams `count` frames at 120 fps over an impaired link and checks every one arrives intact and in order.
    private func stream(count: Int, impairment: LoopbackLink.Impairment, file: StaticString = #filePath, line: UInt = #line) -> (keyframeRequests: Int, retransmits: UInt32) {
        let (host, viewer, link) = makePair(impairment)
        let lock = NSLock()
        var received: [(UInt32, Data)] = []
        var keyRequests = 0
        var pendingKey = false
        let done = expectation(description: "all frames")
        viewer.onVideoFrame = { f in
            lock.lock()
            received.append((f.id, f.data))
            let n = received.count
            lock.unlock()
            if n == count { done.fulfill() }
        }
        viewer.onNeedKeyframe = {
            lock.lock()
            keyRequests += 1
            pendingKey = true
            lock.unlock()
        }
        host.start()
        viewer.start()
        var sent: [Data] = []
        for i in 0..<count {
            // Mix of small delta frames and big ones that need pacing.
            let size = i == 0 ? 180_000 : (i % 25 == 0 ? 90_000 : 6_000 + (i * 977) % 30_000)
            lock.lock()
            let key = i == 0 || pendingKey
            pendingKey = false
            lock.unlock()
            let f = frame(i, size: size)
            sent.append(f)
            host.sendVideoFrame(f, keyframe: key)
            usleep(8_000)
        }
        wait(for: [done], timeout: 10)
        lock.lock()
        XCTAssertEqual(received.map(\.0), Array(0..<UInt32(count)), "frames out of order or missing", file: file, line: line)
        for (id, data) in received {
            XCTAssertEqual(data, sent[Int(id)], "frame \(id) corrupted", file: file, line: line)
        }
        let result = (keyRequests, host.stats.retransmittedPackets)
        lock.unlock()
        if impairment.lossRate > 0 { XCTAssertGreaterThan(link.a.dropped, 0, file: file, line: line) }
        host.close()
        viewer.close()
        return result
    }

    func testCleanLinkDeliversEverythingWithoutRepair() {
        let r = stream(count: 150, impairment: .init())
        XCTAssertEqual(r.keyframeRequests, 0)
        XCTAssertEqual(r.retransmits, 0)
    }

    func testJitterWithoutLossCausesNoRetransmits() {
        let r = stream(count: 150, impairment: .init(lossRate: 0, delay: 0.003, jitter: 0.004))
        XCTAssertEqual(r.keyframeRequests, 0)
        // A packet held back longer than the tail timeout can trigger an early (harmless) repair,
        // but jitter must not be mistaken for loss wholesale: ~3000 packets are sent here.
        XCTAssertLessThan(r.retransmits, 30, "in-order jitter must not look like loss")
    }

    func testFivePercentLossIsRepairedByRetransmission() {
        let r = stream(count: 200, impairment: .init(lossRate: 0.05, delay: 0.002, jitter: 0.002))
        XCTAssertEqual(r.keyframeRequests, 0, "NACKs should repair 5% loss without falling back to keyframes")
        XCTAssertGreaterThan(r.retransmits, 0)
    }

    func testHeavyLossWithReorderingStillDeliversInOrder() {
        _ = stream(count: 150, impairment: .init(lossRate: 0.20, delay: 0.002, jitter: 0.003, allowReordering: true))
    }

    func testAudioAndClockSync() {
        let (host, viewer, _) = makePair(.init(delay: 0.004))
        let got = expectation(description: "audio")
        got.expectedFulfillmentCount = 50
        var seqs: [UInt32] = []
        let lock = NSLock()
        viewer.onAudio = { seq, ts, payload in
            lock.lock()
            seqs.append(seq)
            XCTAssertEqual(ts, seq * 240)
            XCTAssertEqual(payload.count, 960)
            lock.unlock()
            got.fulfill()
        }
        host.start()
        viewer.start()
        for i in 0..<50 {
            host.sendAudio(Data(repeating: UInt8(i), count: 960), timestamp: UInt32(i) * 240)
            usleep(2_000)
        }
        wait(for: [got], timeout: 5)
        XCTAssertEqual(seqs, Array(0..<50))
        usleep(300_000)
        // 4 ms each way.
        XCTAssertEqual(viewer.rtt, 0.008, accuracy: 0.004)
        // Same machine, same clock: the estimated offset must be ~0.
        XCTAssertLessThan(abs(viewer.remoteClockOffsetMicros), 2_000)
        XCTAssertLessThan(viewer.silence, 0.5)
        host.close()
        viewer.close()
    }

    func testForgedAndForeignDatagramsAreIgnored() {
        let (host, viewer, link) = makePair(.init())
        let got = expectation(description: "frame")
        viewer.onVideoFrame = { _ in got.fulfill() }
        host.start()
        viewer.start()
        usleep(50_000)
        // Inject junk straight into the viewer's link, as an off-path attacker could.
        DispatchQueue(label: "attacker").sync {
            for size in [0, 1, 24, 200, 1200] { link.a.send([Data(repeating: 0x41, count: size)]) }
        }
        host.sendVideoFrame(frame(0, size: 3000), keyframe: true)
        wait(for: [got], timeout: 3)
        XCTAssertGreaterThanOrEqual(viewer.stats.undecryptable, 4)
        host.close()
        viewer.close()
    }
}

final class ImpairedLinkTests: XCTestCase {
    /// What it holds back still arrives, all of it and in the order it was sent — unevenly, as over Wi-Fi.
    func testJitterDelaysWithoutReorderingOrLosing() {
        let qa = DispatchQueue(label: "t.a"), qb = DispatchQueue(label: "t.b")
        let pair = LoopbackLink.pair(queueA: qa, queueB: qb)
        let impaired = ImpairedLink(pair.b, queue: qb, impairment: .init(jitter: 0.004, stall: 0.03, stallEvery: 0.1))
        let lock = NSLock()
        var received: [(index: UInt8, at: Double)] = []
        let done = expectation(description: "all arrive")
        impaired.onReceive = { datagram in
            lock.lock()
            received.append((datagram[0], Clock.now()))
            let n = received.count
            lock.unlock()
            if n == 200 { done.fulfill() }
        }
        let start = Clock.now()
        for i in 0..<200 {
            pair.a.send([Data([UInt8(i)])])
            usleep(1000)
        }
        wait(for: [done], timeout: 5)
        lock.lock()
        defer { lock.unlock() }
        XCTAssertEqual(received.map(\.index), (0..<200).map { UInt8($0) })
        // Sent a millisecond apart; a stall shows as a silence several times that, followed by a rush.
        let gaps = zip(received, received.dropFirst()).map { $1.at - $0.at }
        XCTAssertGreaterThan(gaps.max() ?? 0, 0.015)
        XCTAssertLessThan((received.last?.at ?? 0) - start, 1.0)
    }

    func testLossDropsAboutTheShareAsked() {
        let qa = DispatchQueue(label: "t.a"), qb = DispatchQueue(label: "t.b")
        let pair = LoopbackLink.pair(queueA: qa, queueB: qb)
        let impaired = ImpairedLink(pair.b, queue: qb, impairment: .init(lossRate: 0.2))
        let lock = NSLock()
        var count = 0
        impaired.onReceive = { _ in
            lock.lock()
            count += 1
            lock.unlock()
        }
        pair.a.send((0..<2000).map { Data([UInt8($0 & 0xFF)]) })
        qb.sync {} // everything sent has been delivered (or dropped) by the time this returns
        qb.sync {}
        lock.lock()
        defer { lock.unlock() }
        XCTAssertGreaterThan(count, 1450)
        XCTAssertLessThan(count, 1750)
    }
}

final class ControlChannelTests: XCTestCase {
    /// Full handshake over real loopback TCP: greeting exchange, key derivation, sealed hello/welcome.
    private func handshake(hostKey: String, clientKey: String) -> (clientResult: Result<Welcome, ControlChannel.CloseReason>, hostSawHello: Bool) {
        let queue = DispatchQueue(label: "t.control")
        let listener = try! NWListener(using: ControlChannel.tcpParameters(), on: .any)
        var hostChannel: ControlChannel?
        var hostSawHello = false
        let listening = expectation(description: "listening")
        listener.stateUpdateHandler = { if case .ready = $0 { listening.fulfill() } }
        listener.newConnectionHandler = { conn in
            let ch = ControlChannel(connection: conn, queue: queue)
            hostChannel = ch
            var keysInstalled = false
            ch.onFrame = { frame in
                if !keysInstalled {
                    guard let clientNonce = try? Handshake.parseGreeting(frame) else { return ch.close(.protocolViolation) }
                    let hostNonce = Handshake.randomNonce()
                    ch.sendPlainThenInstallKeys(Handshake.greeting(nonce: hostNonce),
                                                keys: SessionKeys.derive(accessKey: hostKey, clientNonce: clientNonce, hostNonce: hostNonce, role: .host))
                    keysInstalled = true
                } else if case .hello = try? ControlMessage(decoding: frame) {
                    hostSawHello = true
                    ch.send(.welcome(Welcome(hostName: "host", appVersion: "1", udpPort: 1234, sessionToken: Data(count: 16), hasVirtualCamera: true, hasVirtualMic: true)))
                }
            }
            ch.start()
        }
        listener.start(queue: queue)
        wait(for: [listening], timeout: 3)

        let done = expectation(description: "client finished")
        var result: Result<Welcome, ControlChannel.CloseReason> = .failure(.local)
        var finished = false
        let client = ControlChannel(connection: NWConnection(host: "127.0.0.1", port: listener.port!, using: ControlChannel.tcpParameters()), queue: queue)
        let clientNonce = Handshake.randomNonce()
        var clientKeys = false
        client.onReady = { client.sendFrame(Handshake.greeting(nonce: clientNonce)) }
        client.onFrame = { frame in
            if !clientKeys {
                guard let hostNonce = try? Handshake.parseGreeting(frame) else { return }
                client.installKeys(SessionKeys.derive(accessKey: clientKey, clientNonce: clientNonce, hostNonce: hostNonce, role: .client))
                clientKeys = true
                client.send(.hello(Hello(clientName: "c", appVersion: "1", video: VideoRequest(viewportWidth: 100, viewportHeight: 100))))
            } else if case let .welcome(w)? = try? ControlMessage(decoding: frame), !finished {
                finished = true
                result = .success(w)
                done.fulfill()
            }
        }
        client.onClosed = { reason in
            if !finished {
                finished = true
                result = .failure(reason)
                done.fulfill()
            }
        }
        client.start()
        wait(for: [done], timeout: 5)
        client.close()
        hostChannel?.close()
        listener.cancel()
        return (result, hostSawHello)
    }

    func testHandshakeWithMatchingKey() throws {
        let r = handshake(hostKey: "ABCDE-FGHJK-LMNPQ-RSTUV", clientKey: "abcde fghjk lmnpq rstuv")
        XCTAssertTrue(r.hostSawHello)
        XCTAssertEqual(try r.clientResult.get().udpPort, 1234)
    }

    func testHandshakeWithWrongKeyIsRejected() {
        let r = handshake(hostKey: "ABCDE-FGHJK-LMNPQ-RSTUV", clientKey: "ZZZZZ-FGHJK-LMNPQ-RSTUV")
        XCTAssertFalse(r.hostSawHello, "host must not act on a hello it cannot authenticate")
        guard case .failure = r.clientResult else { return XCTFail("client should not get a welcome") }
    }
}
