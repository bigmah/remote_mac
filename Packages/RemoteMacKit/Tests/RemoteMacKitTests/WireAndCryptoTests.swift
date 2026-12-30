import CryptoKit
import XCTest
@testable import RemoteMacKit

final class WireTests: XCTestCase {
    func testControlMessagesRoundTrip() throws {
        let video = VideoRequest(viewportWidth: 3024, viewportHeight: 1964, maxFPS: 120, maxBitrateKbps: 60_000, prefer444: true, clientSideCursor: true, maxLongEdge: 2560,
                                 viewportScale: 2, display: .matched)
        let messages: [ControlMessage] = [
            .hello(Hello(clientName: "MacBook Pro — ünïcode", appVersion: "1.0", video: video)),
            .welcome(Welcome(hostName: "mini", appVersion: "1.0", udpPort: 47823, sessionToken: Data((0..<16).map { UInt8($0) }), hasVirtualCamera: true, hasVirtualMic: false)),
            .reject(reason: "busy"),
            .input(.mouseMove(x: 0.25, y: 0.75, dx: -3, dy: 4.5)),
            .input(.mouseButton(button: 1, down: true, x: 0.1, y: 0.9, clickCount: 2, modifiers: 0x100000)),
            .input(.scroll(dx: 0, dy: -12.5, phase: 2, momentumPhase: 0, continuous: true, x: 0.5, y: 0.5, modifiers: 0)),
            .input(.key(code: 36, down: true, isRepeat: false, modifiers: 0x20000)),
            .input(.flagsChanged(code: 55, modifiers: 0x100000)),
            .input(.magnify(delta: 0.03, phase: 4)),
            .videoRequest(video),
            .videoRequest(VideoRequest(viewportWidth: 3024, viewportHeight: 1964, maxFPS: 8, maxBitrateKbps: 1000, maxLongEdge: 480, viewportScale: 2, display: .hostsOwn,
                                       systemAudio: false, idle: true)),
            .streamInfo(StreamInfo(width: 2560, height: 1440, displayPointsWidth: 2560, displayPointsHeight: 1440, fps: 60, codec: .hevc, chroma444: true, cursorInVideo: false)),
            .streamInfo(StreamInfo(width: 3456, height: 2160, displayPointsWidth: 1728, displayPointsHeight: 1080, fps: 120, codec: .hevc, chroma444: false, cursorInVideo: false,
                                   displayRefresh: 120, displayMadeForViewer: true)),
            .requestKeyframe,
            .cursorShape(CursorShape(id: 0xDEAD_BEEF_0000_0001, hotX: 4, hotY: 4, width: 17, height: 23, png: Data(repeating: 7, count: 900))),
            .cursorVisible(false),
            .deviceDemand(camera: true, microphone: false),
            .uplinkState(camera: false, microphone: true),
            .receiverReport(ReceiverReport(framesDelivered: 600, packetsReceived: 20000, packetsLost: 12, keyframeRequests: 1, excessDelayMs: 3.5, rttMs: 2.25)),
            .clipboard("hello\nworld 🌍"),
            .hostReport(HostReport(capturedFPS: 118.5, sentFPS: 117, lostFPS: 1.5, encodeMs: 6.25, captureGaps: 2)),
            .bye(reason: "user"),
        ]
        for m in messages {
            XCTAssertEqual(try ControlMessage(decoding: m.encoded()), m)
        }
    }

    /// Fields added to a message later sit at its end. A newer app reading an older one's message takes
    /// the defaults for them; an older app reading a newer one's simply stops where its version ends.
    func testMessagesFromBeforeTheDisplayFieldsStillDecode() throws {
        let request = VideoRequest(viewportWidth: 3024, viewportHeight: 1964, maxFPS: 120, maxBitrateKbps: 60_000, prefer444: false, clientSideCursor: true,
                                   maxLongEdge: 0, viewportScale: 2, display: .matched, systemAudio: false, idle: true, screen: 2)
        // What a viewer from before a Mac had more screens than its desktop sends: the host takes it
        // to want the desktop.
        var beforeScreens = request
        beforeScreens.screen = 0
        // One from before the sound and idle fields existed: taken to want sound, and to be looking.
        var beforeTiles = beforeScreens
        beforeTiles.systemAudio = true
        beforeTiles.idle = false
        // And one from before the display fields.
        var asSentBefore = beforeTiles
        asSentBefore.viewportScale = 0
        asSentBefore.display = .automatic
        for (cut, expected) in [(0, request), (1, beforeScreens), (3, beforeTiles), (5, asSentBefore)] {
            for message in [ControlMessage.videoRequest(request), .hello(Hello(clientName: "old", appVersion: "0.9", video: request))] {
                let old = message.encoded().dropLast(cut) // what a viewer from before the fields existed sends
                switch try ControlMessage(decoding: Data(old)) {
                case let .videoRequest(v): XCTAssertEqual(v, expected)
                case let .hello(h): XCTAssertEqual(h.video, expected)
                default: XCTFail("decoded as something else")
                }
            }
        }
        // No scale, no display made to fit: an older viewer is shown the host's own display, as it always was.
        XCTAssertNil(MatchedDisplayShape(fitting: asSentBefore))

        let info = StreamInfo(width: 3456, height: 2160, displayPointsWidth: 1728, displayPointsHeight: 1080, fps: 120, codec: .hevc, chroma444: false, cursorInVideo: false,
                              displayRefresh: 120, displayMadeForViewer: true)
        guard case let .streamInfo(decoded) = try ControlMessage(decoding: Data(ControlMessage.streamInfo(info).encoded().dropLast(2))) else { return XCTFail("not a stream info") }
        var infoAsSentBefore = info
        infoAsSentBefore.displayRefresh = 0
        infoAsSentBefore.displayMadeForViewer = false
        XCTAssertEqual(decoded, infoAsSentBefore)

        // A display choice from a later version that this one doesn't know: show the host's own.
        var future = ControlMessage.videoRequest(request).encoded()
        future[future.count - 4] = 200
        guard case let .videoRequest(v) = try ControlMessage(decoding: future) else { return XCTFail("not a video request") }
        XCTAssertEqual(v.display, .hostsOwn)

        // A host from before there were more screens says nothing of them: it has none.
        var welcome = Welcome(hostName: "mini", appVersion: "1.0", udpPort: 47823, sessionToken: Data((0..<16).map { UInt8($0) }), hasVirtualCamera: true, hasVirtualMic: true,
                              extraScreens: 3, takesAsks: true)
        let encoded = ControlMessage.welcome(welcome).encoded()
        XCTAssertEqual(try ControlMessage(decoding: encoded), .welcome(welcome))
        // Nor one from before it could be asked about them.
        welcome.takesAsks = false
        XCTAssertEqual(try ControlMessage(decoding: Data(encoded.dropLast(1))), .welcome(welcome))
        welcome.extraScreens = 0
        XCTAssertEqual(try ControlMessage(decoding: Data(encoded.dropLast(2))), .welcome(welcome))
    }

    func testDisplayMadeToFitTheViewer() {
        func shape(_ w: UInt16, _ h: UInt16, scale: UInt8, fps: UInt8 = 120) -> MatchedDisplayShape? {
            MatchedDisplayShape(fitting: VideoRequest(viewportWidth: w, viewportHeight: h, maxFPS: fps, viewportScale: scale))
        }
        // A Retina window: the same points, two pixels each, so the stream is the window pixel for pixel.
        XCTAssertEqual(shape(3456, 2160, scale: 2), MatchedDisplayShape(pointsWide: 1728, pointsHigh: 1080, hiDPI: true, refreshRate: 120))
        XCTAssertEqual(shape(3456, 2160, scale: 2)?.pixelsWide, 3456)
        XCTAssertEqual(shape(3026, 1954, scale: 2), MatchedDisplayShape(pointsWide: 1513, pointsHigh: 977, hiDPI: true, refreshRate: 120))
        // A screen that isn't Retina: one pixel per point, sides rounded down to even numbers.
        XCTAssertEqual(shape(2560, 1440, scale: 1), MatchedDisplayShape(pointsWide: 2560, pointsHigh: 1440, hiDPI: false, refreshRate: 120))
        XCTAssertEqual(shape(1513, 977, scale: 1), MatchedDisplayShape(pointsWide: 1512, pointsHigh: 976, hiDPI: false, refreshRate: 120))
        // The display refreshes as fast as the viewer's screen, never slower than an ordinary monitor.
        XCTAssertEqual(shape(3456, 2160, scale: 2, fps: 60)?.refreshRate, 60)
        XCTAssertEqual(shape(3456, 2160, scale: 2, fps: 30)?.refreshRate, 60)
        XCTAssertEqual(shape(3456, 2160, scale: 2, fps: 100)?.refreshRate, 100)
        // A small window gets a workable desktop in its own shape.
        let small = shape(1400, 900, scale: 2)! // 700×450 points
        XCTAssertEqual(small.pointsWide, 1024)
        XCTAssertEqual(Double(small.pointsWide) / Double(small.pointsHigh), 700.0 / 450.0, accuracy: 0.003)
        XCTAssertGreaterThanOrEqual(small.pointsHigh, 640)
        // Nothing larger than a display can hold, still in the window's shape.
        let huge = shape(10240, 5760, scale: 2)! // a 5120×2880-point window
        XCTAssertLessThanOrEqual(huge.pixelsWide, 7680)
        XCTAssertLessThanOrEqual(huge.pixelsHigh, 4320)
        XCTAssertEqual(Double(huge.pointsWide) / Double(huge.pointsHigh), 16.0 / 9.0, accuracy: 0.003)
        // Not enough to go on.
        XCTAssertNil(shape(3456, 2160, scale: 0))
        XCTAssertNil(shape(40, 40, scale: 2))
    }

    func testTruncatedMessagesThrowInsteadOfCrashing() {
        let full = ControlMessage.cursorShape(CursorShape(id: 1, hotX: 0, hotY: 0, width: 16, height: 16, png: Data(repeating: 1, count: 64))).encoded()
        for n in 0..<full.count {
            XCTAssertThrowsError(try ControlMessage(decoding: full.prefix(n)))
        }
        XCTAssertThrowsError(try ControlMessage(decoding: Data([200])))
    }

    func testReaderWorksOnSlices() throws {
        // Data slices keep their parent's indices; the reader must not assume a zero base.
        var w = ByteWriter()
        w.u32(0xAABB_CCDD); w.u16(0x1122); w.string("ok")
        let padded = Data([9, 9, 9]) + w.data
        var r = ByteReader(padded.dropFirst(3))
        XCTAssertEqual(try r.u32(), 0xAABB_CCDD)
        XCTAssertEqual(try r.u16(), 0x1122)
        XCTAssertEqual(try r.string(), "ok")
        XCTAssertEqual(r.remaining, 0)
    }
}

final class CryptoTests: XCTestCase {
    private func keys(_ a: String = "ABCDE-FGHJK-LMNPQ-RSTUV", _ b: String? = nil) -> (host: SessionKeys, client: SessionKeys) {
        let cn = Handshake.randomNonce(), hn = Handshake.randomNonce()
        return (SessionKeys.derive(accessKey: a, clientNonce: cn, hostNonce: hn, role: .host),
                SessionKeys.derive(accessKey: b ?? a, clientNonce: cn, hostNonce: hn, role: .client))
    }

    func testAccessKeyGenerationAndNormalisation() {
        let k = AccessKey.generate()
        XCTAssertTrue(AccessKey.isValid(k))
        XCTAssertEqual(k.count, 23) // 20 symbols + 3 dashes
        XCTAssertEqual(AccessKey.normalize(" abcde fghjk-lmnpq_rstuv "), "ABCDEFGHJKLMNPQRSTUV")
        XCTAssertFalse(AccessKey.isValid("ABCDE"))
        XCTAssertNotEqual(AccessKey.generate(), AccessKey.generate())
    }

    func testSealOpenBothDirections() throws {
        let k = keys()
        let sealer = Sealer(key: k.client.send, channel: 1)
        let opener = Opener(key: k.host.receive, channel: 1, enforceOrder: false)
        for size in [0, 1, 15, 16, 17, 1160, 70_000] {
            let msg = Data((0..<size).map { UInt8(truncatingIfNeeded: $0) })
            let sealed = sealer.seal(msg)
            XCTAssertEqual(sealed.count, size + Sealer.overhead)
            XCTAssertEqual(try opener.open(sealed), msg)
        }
        // The reverse direction uses a different key.
        let back = Sealer(key: k.host.send, channel: 1).seal(Data("x".utf8))
        XCTAssertThrowsError(try opener.open(back))
        XCTAssertEqual(try Opener(key: k.client.receive, channel: 1, enforceOrder: false).open(back), Data("x".utf8))
    }

    func testWrongAccessKeyFailsAuthentication() {
        let k = keys("ABCDE-FGHJK-LMNPQ-RSTUV", "ABCDE-FGHJK-LMNPQ-RSTUW")
        let sealed = Sealer(key: k.client.send, channel: 0).seal(Data("hello".utf8))
        XCTAssertThrowsError(try Opener(key: k.host.receive, channel: 0, enforceOrder: true).open(sealed)) {
            XCTAssertEqual($0 as? CryptoError, .authenticationFailed)
        }
    }

    func testTamperingAndChannelSeparation() throws {
        let k = keys()
        let sealed = Sealer(key: k.client.send, channel: 0).seal(Data("move mouse".utf8))
        for i in 0..<sealed.count {
            var bad = sealed
            bad[i] ^= 0x01
            XCTAssertThrowsError(try Opener(key: k.host.receive, channel: 0, enforceOrder: false).open(bad), "flipped byte \(i) was accepted")
        }
        // A TCP-channel message must not be accepted on the UDP channel.
        XCTAssertThrowsError(try Opener(key: k.host.receive, channel: 1, enforceOrder: false).open(sealed))
        XCTAssertThrowsError(try Opener(key: k.host.receive, channel: 0, enforceOrder: false).open(sealed.prefix(10)))
    }

    func testOrderedChannelRejectsReplay() throws {
        let k = keys()
        let sealer = Sealer(key: k.client.send, channel: 0)
        let opener = Opener(key: k.host.receive, channel: 0, enforceOrder: true)
        let a = sealer.seal(Data("a".utf8)), b = sealer.seal(Data("b".utf8))
        XCTAssertEqual(try opener.open(a), Data("a".utf8))
        XCTAssertEqual(try opener.open(b), Data("b".utf8))
        XCTAssertThrowsError(try opener.open(a)) { XCTAssertEqual($0 as? CryptoError, .replayed) }
        XCTAssertThrowsError(try opener.open(b)) { XCTAssertEqual($0 as? CryptoError, .replayed) }
    }

    func testGreetingParsing() throws {
        let nonce = Handshake.randomNonce()
        XCTAssertEqual(try Handshake.parseGreeting(Handshake.greeting(nonce: nonce)), nonce)
        XCTAssertThrowsError(try Handshake.parseGreeting(Data("GET / HTTP/1.1\r\n\r\n".utf8)))
        XCTAssertThrowsError(try Handshake.parseGreeting(Handshake.greeting(nonce: nonce) + Data([0])))
    }
}
