import CryptoKit
import XCTest
@testable import RemoteMacKit

final class WireTests: XCTestCase {
    func testControlMessagesRoundTrip() throws {
        let video = VideoRequest(viewportWidth: 3024, viewportHeight: 1964, maxFPS: 120, maxBitrateKbps: 60_000, prefer444: true, clientSideCursor: true, maxLongEdge: 2560)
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
            .streamInfo(StreamInfo(width: 2560, height: 1440, displayPointsWidth: 2560, displayPointsHeight: 1440, fps: 60, codec: .hevc, chroma444: true, cursorInVideo: false)),
            .requestKeyframe,
            .cursorShape(CursorShape(id: 0xDEAD_BEEF_0000_0001, hotX: 4, hotY: 4, width: 17, height: 23, png: Data(repeating: 7, count: 900))),
            .cursorVisible(false),
            .deviceDemand(camera: true, microphone: false),
            .uplinkState(camera: false, microphone: true),
            .receiverReport(ReceiverReport(framesDelivered: 600, packetsReceived: 20000, packetsLost: 12, keyframeRequests: 1, excessDelayMs: 3.5, rttMs: 2.25)),
            .clipboard("hello\nworld 🌍"),
            .bye(reason: "user"),
        ]
        for m in messages {
            XCTAssertEqual(try ControlMessage(decoding: m.encoded()), m)
        }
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
