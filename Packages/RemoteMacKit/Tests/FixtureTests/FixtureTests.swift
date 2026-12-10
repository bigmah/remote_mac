import XCTest
@testable import RemoteMacKit

/// The same bytes from Swift and from Rust.
///
/// Everything either app puts on the wire is written here from fixed inputs — every control message, the
/// greeting, the session's keys, sealed frames, a video frame cut into datagrams — and compared with
/// the files in `crates/remotemac-core/tests/fixtures/`: `swift/` is what this code writes, `rust/` what
/// the Rust crates write from the same inputs (`crates/remotemac-core/tests/fixtures.rs`, which does the
/// same from its side). A difference in either is a change to the wire format.
///
/// To write `swift/` afresh after changing the format on purpose:
///
///     RM_WRITE_FIXTURES=1 swift test --filter FixtureTests
///     RM_WRITE_FIXTURES=1 cargo test -p remotemac-core --test fixtures
final class FixtureTests: XCTestCase {
    static let accessKey = "ABCDE-FGHJK-LMNPQ-RSTUV"
    static let clientNonce = Data((0..<16).map { UInt8($0) })
    static let hostNonce = Data((16..<32).map { UInt8($0) })
    static let token = Data((0..<16).map { UInt8(0xA0 + $0) })

    static let video = VideoRequest(viewportWidth: 3024, viewportHeight: 1964, maxFPS: 120, maxBitrateKbps: 60_000, prefer444: true, clientSideCursor: true,
                                    maxLongEdge: 2560, viewportScale: 2, display: .matched)
    /// A tile in a grid of Macs that nobody is looking at.
    static let tile = VideoRequest(viewportWidth: 3024, viewportHeight: 1964, maxFPS: 8, maxBitrateKbps: 1000, prefer444: false, clientSideCursor: false,
                                   maxLongEdge: 480, viewportScale: 2, display: .hostsOwn, systemAudio: false, idle: true)
    static let hello = ControlMessage.hello(Hello(clientName: "MacBook Pro — ünïcode", appVersion: "1.0", video: video))
    static let welcome = ControlMessage.welcome(Welcome(hostName: "mini", appVersion: "1.0", udpPort: 47823, sessionToken: token, hasVirtualCamera: true, hasVirtualMic: false))
    static let move = ControlMessage.input(.mouseMove(x: 0.25, y: 0.75, dx: -3, dy: 4.5))

    static let messages: [ControlMessage] = [
        hello,
        welcome,
        .reject(reason: "busy"),
        move,
        .input(.mouseButton(button: 1, down: true, x: 0.1, y: 0.9, clickCount: 2, modifiers: 0x100000)),
        .input(.scroll(dx: 0, dy: -12.5, phase: 2, momentumPhase: 0, continuous: true, x: 0.5, y: 0.5, modifiers: 0)),
        .input(.key(code: 36, down: true, isRepeat: false, modifiers: 0x20000)),
        .input(.flagsChanged(code: 55, modifiers: 0x100000)),
        .input(.magnify(delta: 0.03, phase: 4)),
        .videoRequest(video),
        .videoRequest(tile),
        .streamInfo(StreamInfo(width: 2560, height: 1440, displayPointsWidth: 2560, displayPointsHeight: 1440, fps: 60, codec: .h264, chroma444: true, cursorInVideo: true)),
        .streamInfo(StreamInfo(width: 3456, height: 2160, displayPointsWidth: 1728, displayPointsHeight: 1080, fps: 120, codec: .hevc, chroma444: false, cursorInVideo: false,
                               displayRefresh: 120, displayMadeForViewer: true)),
        .requestKeyframe,
        .cursorShape(CursorShape(id: 0xDEAD_BEEF_0000_0001, hotX: 4, hotY: 4.5, width: 17, height: 23, png: Data((0..<300).map { UInt8(truncatingIfNeeded: $0 &* 7) }))),
        .cursorVisible(false),
        .cursorVisible(true),
        .deviceDemand(camera: true, microphone: false),
        .uplinkState(camera: false, microphone: true),
        .receiverReport(ReceiverReport(framesDelivered: 600, packetsReceived: 20000, packetsLost: 12, keyframeRequests: 1, excessDelayMs: 3.5, rttMs: 2.25)),
        .clipboard("hello\nworld 🌍"),
        .bye(reason: "user"),
        .hostReport(HostReport(capturedFPS: 118.5, sentFPS: 117, lostFPS: 1.5, encodeMs: 6.25, captureGaps: 2)),
    ]

    static let frame = Data((0..<2500).map { UInt8(truncatingIfNeeded: $0 &* 7 &+ 3) })

    private static func framed(_ parts: [Data]) -> Data {
        var w = ByteWriter()
        for part in parts { w.blob(part) }
        return w.data
    }

    private static func unframed(_ data: Data) throws -> [Data] {
        var r = ByteReader(data)
        var parts: [Data] = []
        while r.remaining > 0 { parts.append(try r.blob()) }
        return parts
    }

    /// Every fixture, by file name.
    static func build() -> [(name: String, data: Data)] {
        let client = SessionKeys.derive(accessKey: accessKey, clientNonce: clientNonce, hostNonce: hostNonce, role: .client)
        let host = SessionKeys.derive(accessKey: "abcde fghjk lmnpq rstuv", clientNonce: clientNonce, hostNonce: hostNonce, role: .host)
        let packets = VideoPacketizer.packetize(frame: frame, frameID: 0x0102_0304, keyframe: true)

        let clientControl = Sealer(key: client.send, channel: 0)
        let hostControl = Sealer(key: host.send, channel: 0)
        let hostMedia = Sealer(key: host.send, channel: 1)
        let clientMedia = Sealer(key: client.send, channel: 1)
        let sealedHello = clientControl.seal(hello.encoded())
        let sealed = [
            sealedHello,
            clientControl.seal(move.encoded()),
            hostControl.seal(welcome.encoded()),
            hostMedia.seal(packets[0]),
            clientMedia.seal(Data([PacketKind.hello.rawValue]) + token),
        ]
        // What a viewer sends down the control connection to start a session: its greeting in the clear,
        // then (once the host's greeting has given it the keys) its hello, sealed. Each is length-framed.
        let greeting = Handshake.greeting(nonce: clientNonce)
        return [
            ("messages.bin", framed(messages.map { $0.encoded() })),
            ("greeting.bin", greeting),
            ("keys.bin", client.send.withUnsafeBytes { Data($0) } + client.receive.withUnsafeBytes { Data($0) }),
            ("sealed.bin", framed(sealed)),
            ("video_packets.bin", framed(packets)),
            ("control_stream.bin", framed([greeting, sealedHello])),
        ]
    }

    private static var directory: URL {
        // …/Packages/RemoteMacKit/Tests/FixtureTests/FixtureTests.swift → the repository
        var url = URL(fileURLWithPath: #filePath)
        for _ in 0..<5 { url.deleteLastPathComponent() }
        return url.appendingPathComponent("crates/remotemac-core/tests/fixtures")
    }

    func testSwiftWritesWhatIsInTheFixtures() throws {
        let directory = Self.directory.appendingPathComponent("swift")
        if ProcessInfo.processInfo.environment["RM_WRITE_FIXTURES"] != nil {
            try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
            for fixture in Self.build() { try fixture.data.write(to: directory.appendingPathComponent(fixture.name)) }
        }
        for fixture in Self.build() {
            let stored = try Data(contentsOf: directory.appendingPathComponent(fixture.name))
            XCTAssertEqual(stored, fixture.data, "\(fixture.name) is not what this code writes any more")
        }
    }

    func testRustWritesTheSameBytes() throws {
        let directory = Self.directory.appendingPathComponent("rust")
        for fixture in Self.build() {
            let theirs = try Data(contentsOf: directory.appendingPathComponent(fixture.name))
            XCTAssertEqual(theirs, fixture.data, "\(fixture.name): the Rust crates write something else")
        }
    }

    /// And what Rust wrote is understood here: every message, the greeting, the sealed frames.
    func testRustFixturesAreReadBack() throws {
        let directory = Self.directory.appendingPathComponent("rust")
        let encoded = try Self.unframed(Data(contentsOf: directory.appendingPathComponent("messages.bin")))
        XCTAssertEqual(try encoded.map { try ControlMessage(decoding: $0) }, Self.messages)

        XCTAssertEqual(try Handshake.parseGreeting(Data(contentsOf: directory.appendingPathComponent("greeting.bin"))), Self.clientNonce)

        let host = SessionKeys.derive(accessKey: Self.accessKey, clientNonce: Self.clientNonce, hostNonce: Self.hostNonce, role: .host)
        let client = SessionKeys.derive(accessKey: Self.accessKey, clientNonce: Self.clientNonce, hostNonce: Self.hostNonce, role: .client)
        let sealed = try Self.unframed(Data(contentsOf: directory.appendingPathComponent("sealed.bin")))
        XCTAssertEqual(sealed.count, 5)
        let hostControl = Opener(key: host.receive, channel: 0, enforceOrder: true)
        XCTAssertEqual(try ControlMessage(decoding: hostControl.open(sealed[0])), Self.hello)
        XCTAssertEqual(try ControlMessage(decoding: hostControl.open(sealed[1])), Self.move)
        XCTAssertEqual(try ControlMessage(decoding: Opener(key: client.receive, channel: 0, enforceOrder: true).open(sealed[2])), Self.welcome)
        let packets = try Self.unframed(Data(contentsOf: directory.appendingPathComponent("video_packets.bin")))
        XCTAssertEqual(try Opener(key: client.receive, channel: 1, enforceOrder: false).open(sealed[3]), packets[0])
        XCTAssertEqual(try Opener(key: host.receive, channel: 1, enforceOrder: false).open(sealed[4]), Data([6]) + Self.token)

        // The datagrams go back together into the frame they were cut from.
        let assembler = FrameAssembler()
        for packet in packets { assembler.ingest(packet, now: 0) }
        let out = assembler.process(now: 0)
        XCTAssertEqual(out.frames.map(\.id), [0x0102_0304])
        XCTAssertEqual(out.frames.first?.data, Self.frame)
        XCTAssertEqual(out.frames.first?.keyframe, true)
    }
}
