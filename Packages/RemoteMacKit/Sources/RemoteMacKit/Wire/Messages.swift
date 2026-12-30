import Foundation

// MARK: - Input

/// Keyboard / pointer events sent from the viewer to the host.
/// Positions are normalised to the captured display (0…1, origin top-left).
public enum InputEvent: Equatable {
    case mouseMove(x: Float, y: Float, dx: Float, dy: Float)
    /// button: 0 left, 1 right, 2+ other.
    case mouseButton(button: UInt8, down: Bool, x: Float, y: Float, clickCount: UInt8, modifiers: UInt32)
    /// Pixel-precise scroll with the trackpad gesture/momentum phases preserved so the
    /// host gets the same inertial scrolling a local trackpad would produce.
    case scroll(dx: Float, dy: Float, phase: UInt8, momentumPhase: UInt8, continuous: Bool, x: Float, y: Float, modifiers: UInt32)
    case key(code: UInt16, down: Bool, isRepeat: Bool, modifiers: UInt32)
    case flagsChanged(code: UInt16, modifiers: UInt32)
    /// Trackpad pinch (NSEvent.magnification delta) with gesture phase.
    case magnify(delta: Float, phase: UInt8)

    func encode(into w: inout ByteWriter) {
        switch self {
        case let .mouseMove(x, y, dx, dy):
            w.u8(1); w.f32(x); w.f32(y); w.f32(dx); w.f32(dy)
        case let .mouseButton(button, down, x, y, clickCount, modifiers):
            w.u8(2); w.u8(button); w.bool(down); w.f32(x); w.f32(y); w.u8(clickCount); w.u32(modifiers)
        case let .scroll(dx, dy, phase, momentumPhase, continuous, x, y, modifiers):
            w.u8(3); w.f32(dx); w.f32(dy); w.u8(phase); w.u8(momentumPhase); w.bool(continuous); w.f32(x); w.f32(y); w.u32(modifiers)
        case let .key(code, down, isRepeat, modifiers):
            w.u8(4); w.u16(code); w.bool(down); w.bool(isRepeat); w.u32(modifiers)
        case let .flagsChanged(code, modifiers):
            w.u8(5); w.u16(code); w.u32(modifiers)
        case let .magnify(delta, phase):
            w.u8(6); w.f32(delta); w.u8(phase)
        }
    }

    static func decode(from r: inout ByteReader) throws -> InputEvent {
        switch try r.u8() {
        case 1: return .mouseMove(x: try r.f32(), y: try r.f32(), dx: try r.f32(), dy: try r.f32())
        case 2: return .mouseButton(button: try r.u8(), down: try r.bool(), x: try r.f32(), y: try r.f32(), clickCount: try r.u8(), modifiers: try r.u32())
        case 3: return .scroll(dx: try r.f32(), dy: try r.f32(), phase: try r.u8(), momentumPhase: try r.u8(), continuous: try r.bool(), x: try r.f32(), y: try r.f32(), modifiers: try r.u32())
        case 4: return .key(code: try r.u16(), down: try r.bool(), isRepeat: try r.bool(), modifiers: try r.u32())
        case 5: return .flagsChanged(code: try r.u16(), modifiers: try r.u32())
        case 6: return .magnify(delta: try r.f32(), phase: try r.u8())
        default: throw WireError.unknownType
        }
    }
}

public enum WireError: Error { case unknownType, malformed }

// MARK: - Session setup

public enum VideoCodec: UInt8, Equatable, Sendable {
    case hevc = 1
    case h264 = 2
}

/// Which of the host's displays the viewer is shown.
public enum RemoteDisplayChoice: UInt8, Equatable, Sendable {
    /// A display made for this viewer if the host has no monitor of its own (a Mac mini in a cupboard);
    /// otherwise the host's.
    case automatic = 0
    /// Always a display made for this viewer: the size and sharpness of its window, the refresh rate of
    /// its screen. Monitors attached to the host mirror it for as long as the viewer is connected.
    case matched = 1
    /// Always the host's own display, whatever it is.
    case hostsOwn = 2
}

/// What the viewer would like the host to stream. Sent in the hello and again whenever
/// the viewer window changes size or the user changes a quality setting.
public struct VideoRequest: Equatable {
    /// Viewer drawable size in pixels. The host never streams more pixels than this.
    public var viewportWidth: UInt16
    public var viewportHeight: UInt16
    public var maxFPS: UInt8
    public var maxBitrateKbps: UInt32
    /// Ask for 4:4:4 chroma (sharper coloured text) when both ends support it.
    public var prefer444: Bool
    /// Viewer draws the pointer itself (zero-latency cursor); host leaves it out of the video.
    public var clientSideCursor: Bool
    /// Cap on the long edge of the stream in pixels (0 = no cap beyond the viewport).
    public var maxLongEdge: UInt16
    /// Pixels per point on the viewer's screen (2 on a Retina display), so a display made for the viewer
    /// is as sharp as its window. 0 = not said (a viewer from before this field existed).
    public var viewportScale: UInt8
    public var display: RemoteDisplayChoice
    /// Send the host's sound as well. A tile in a grid of Macs is silent: only the one that fills the
    /// panel is heard. (From a viewer that doesn't say: yes.)
    public var systemAudio: Bool
    /// Nobody is looking (the viewer's panel is hidden): about a frame a second is plenty, and no sound.
    public var idle: Bool
    /// Which of the host's screens: 0 is its desktop, and 1 and up are screens of their own beside it,
    /// each a display the host makes (see `Welcome.extraScreens`). Said in the hello and the same for as
    /// long as the connection lasts. (This app shows and shares the desktop only: the Rust host and
    /// viewer are the ones with more.)
    public var screen: UInt8

    public init(viewportWidth: UInt16, viewportHeight: UInt16, maxFPS: UInt8 = 60, maxBitrateKbps: UInt32 = 40_000,
                prefer444: Bool = false, clientSideCursor: Bool = true, maxLongEdge: UInt16 = 0,
                viewportScale: UInt8 = 0, display: RemoteDisplayChoice = .automatic,
                systemAudio: Bool = true, idle: Bool = false, screen: UInt8 = 0) {
        self.viewportWidth = viewportWidth
        self.viewportHeight = viewportHeight
        self.maxFPS = maxFPS
        self.maxBitrateKbps = maxBitrateKbps
        self.prefer444 = prefer444
        self.clientSideCursor = clientSideCursor
        self.maxLongEdge = maxLongEdge
        self.viewportScale = viewportScale
        self.display = display
        self.systemAudio = systemAudio
        self.idle = idle
        self.screen = screen
    }

    // Fields are only ever added at the end. A reader stops where its own version ends, and takes the
    // defaults for anything a shorter (older) message leaves out, so either end can be the newer one.
    func encode(into w: inout ByteWriter) {
        w.u16(viewportWidth); w.u16(viewportHeight); w.u8(maxFPS); w.u32(maxBitrateKbps)
        w.bool(prefer444); w.bool(clientSideCursor); w.u16(maxLongEdge)
        w.u8(viewportScale); w.u8(display.rawValue)
        w.bool(systemAudio); w.bool(idle)
        w.u8(screen)
    }
    static func decode(from r: inout ByteReader) throws -> VideoRequest {
        var v = VideoRequest(viewportWidth: try r.u16(), viewportHeight: try r.u16(), maxFPS: try r.u8(), maxBitrateKbps: try r.u32(),
                             prefer444: try r.bool(), clientSideCursor: try r.bool(), maxLongEdge: try r.u16())
        if r.remaining >= 2 {
            v.viewportScale = try r.u8()
            // A choice this version doesn't know is one it can't honour: show the host's own display.
            v.display = RemoteDisplayChoice(rawValue: try r.u8()) ?? .hostsOwn
        }
        if r.remaining >= 2 {
            v.systemAudio = try r.bool()
            v.idle = try r.bool()
        }
        if r.remaining >= 1 {
            v.screen = try r.u8()
        }
        return v
    }
}

public struct Hello: Equatable {
    public var clientName: String
    public var appVersion: String
    public var video: VideoRequest
    public init(clientName: String, appVersion: String, video: VideoRequest) {
        self.clientName = clientName
        self.appVersion = appVersion
        self.video = video
    }
}

public struct Welcome: Equatable {
    public var hostName: String
    public var appVersion: String
    public var udpPort: UInt16
    /// Random token the viewer echoes in its first UDP datagram to bind the media flow.
    public var sessionToken: Data
    public var hasVirtualCamera: Bool
    public var hasVirtualMic: Bool
    /// How many screens beside its desktop the host will show (`VideoRequest.screen` 1 to this many).
    /// 0 from one that has only its desktop, or is from before there were any.
    public var extraScreens: UInt8
    /// Whether the host does what a viewer asks about its screens (remove one, start over, send its
    /// log). This app's host doesn't, and a viewer that sees that doesn't ask.
    public var takesAsks: Bool
    public init(hostName: String, appVersion: String, udpPort: UInt16, sessionToken: Data, hasVirtualCamera: Bool, hasVirtualMic: Bool,
                extraScreens: UInt8 = 0, takesAsks: Bool = false) {
        self.hostName = hostName
        self.appVersion = appVersion
        self.udpPort = udpPort
        self.sessionToken = sessionToken
        self.hasVirtualCamera = hasVirtualCamera
        self.hasVirtualMic = hasVirtualMic
        self.extraScreens = extraScreens
        self.takesAsks = takesAsks
    }
}

/// Describes the stream the host is currently producing.
public struct StreamInfo: Equatable {
    public var width: UInt16
    public var height: UInt16
    public var displayPointsWidth: UInt16
    public var displayPointsHeight: UInt16
    public var fps: UInt8
    public var codec: VideoCodec
    public var chroma444: Bool
    /// True when the host is compositing the pointer into the video (viewer should hide its own).
    public var cursorInVideo: Bool
    /// How often the display being shown refreshes (Hz): the most frames per second there can be,
    /// whatever was asked for. 0 = not said.
    public var displayRefresh: UInt8
    /// The display was made for this viewer (see `RemoteDisplayChoice`) rather than being the host's own.
    public var displayMadeForViewer: Bool
    public init(width: UInt16, height: UInt16, displayPointsWidth: UInt16, displayPointsHeight: UInt16, fps: UInt8,
                codec: VideoCodec, chroma444: Bool, cursorInVideo: Bool, displayRefresh: UInt8 = 0, displayMadeForViewer: Bool = false) {
        self.width = width
        self.height = height
        self.displayPointsWidth = displayPointsWidth
        self.displayPointsHeight = displayPointsHeight
        self.fps = fps
        self.codec = codec
        self.chroma444 = chroma444
        self.cursorInVideo = cursorInVideo
        self.displayRefresh = displayRefresh
        self.displayMadeForViewer = displayMadeForViewer
    }
}

public struct CursorShape: Equatable {
    public var id: UInt64
    public var hotX: Float
    public var hotY: Float
    /// Size in points.
    public var width: Float
    public var height: Float
    /// PNG data; empty when the viewer is expected to have `id` cached already.
    public var png: Data
    public init(id: UInt64, hotX: Float, hotY: Float, width: Float, height: Float, png: Data) {
        self.id = id
        self.hotX = hotX
        self.hotY = hotY
        self.width = width
        self.height = height
        self.png = png
    }
}

/// Periodic feedback from whichever side is receiving a video stream.
public struct ReceiverReport: Equatable {
    public var framesDelivered: UInt32
    public var packetsReceived: UInt32
    public var packetsLost: UInt32
    public var keyframeRequests: UInt32
    /// Smoothed queueing delay above the path's observed minimum, in ms.
    public var excessDelayMs: Float
    public var rttMs: Float
    public init(framesDelivered: UInt32, packetsReceived: UInt32, packetsLost: UInt32, keyframeRequests: UInt32, excessDelayMs: Float, rttMs: Float) {
        self.framesDelivered = framesDelivered
        self.packetsReceived = packetsReceived
        self.packetsLost = packetsLost
        self.keyframeRequests = keyframeRequests
        self.excessDelayMs = excessDelayMs
        self.rttMs = rttMs
    }
}

/// What the host's end of the stream did over the last second, for the viewer's statistics: when the
/// picture is not as smooth as it should be, this says whether the frames were never there to send.
public struct HostReport: Equatable {
    /// Frames the screen capture delivered: how often the picture on the host actually changed, up to
    /// the stream's frame rate.
    public var capturedFPS: Float
    /// Frames that were encoded and sent.
    public var sentFPS: Float
    /// Frames captured but never sent: the encoder was still busy with earlier ones, or dropped them.
    public var lostFPS: Float
    /// Median time a frame spent in the encoder.
    public var encodeMs: Float
    /// Captured frames that came a refresh or more later than the one before had led to expect, while
    /// the screen was changing on every refresh: the host's own display stuttering.
    public var captureGaps: Float
    public init(capturedFPS: Float, sentFPS: Float, lostFPS: Float, encodeMs: Float, captureGaps: Float) {
        self.capturedFPS = capturedFPS
        self.sentFPS = sentFPS
        self.lostFPS = lostFPS
        self.encodeMs = encodeMs
        self.captureGaps = captureGaps
    }
}

// MARK: - Control messages

public enum ControlMessage: Equatable {
    case hello(Hello)
    case welcome(Welcome)
    case reject(reason: String)
    case input(InputEvent)
    case videoRequest(VideoRequest)
    case streamInfo(StreamInfo)
    /// Receiver asks the sender of a video stream for a fresh keyframe.
    case requestKeyframe
    case cursorShape(CursorShape)
    case cursorVisible(Bool)
    /// Host tells the viewer whether an app on the host has the virtual camera / mic open.
    case deviceDemand(camera: Bool, microphone: Bool)
    /// Viewer tells the host what it is currently sending.
    case uplinkState(camera: Bool, microphone: Bool)
    case receiverReport(ReceiverReport)
    case clipboard(String)
    case bye(reason: String)
    /// Host tells the viewer how its end of the stream is doing (about once a second). A viewer from
    /// before this existed ignores it, like any message it does not know.
    case hostReport(HostReport)

    public func encoded() -> Data {
        var w = ByteWriter(capacity: 64)
        switch self {
        case let .hello(h):
            w.u8(1); w.string(h.clientName); w.string(h.appVersion); h.video.encode(into: &w)
        case let .welcome(m):
            w.u8(2); w.string(m.hostName); w.string(m.appVersion); w.u16(m.udpPort); w.blob(m.sessionToken)
            w.bool(m.hasVirtualCamera); w.bool(m.hasVirtualMic); w.u8(m.extraScreens); w.bool(m.takesAsks)
        case let .reject(reason):
            w.u8(3); w.string(reason)
        case let .input(e):
            w.u8(4); e.encode(into: &w)
        case let .videoRequest(v):
            w.u8(5); v.encode(into: &w)
        case let .streamInfo(s):
            w.u8(6); w.u16(s.width); w.u16(s.height); w.u16(s.displayPointsWidth); w.u16(s.displayPointsHeight)
            w.u8(s.fps); w.u8(s.codec.rawValue); w.bool(s.chroma444); w.bool(s.cursorInVideo)
            w.u8(s.displayRefresh); w.bool(s.displayMadeForViewer) // added later: see VideoRequest.encode
        case .requestKeyframe:
            w.u8(7)
        case let .cursorShape(c):
            w.u8(8); w.u64(c.id); w.f32(c.hotX); w.f32(c.hotY); w.f32(c.width); w.f32(c.height); w.blob(c.png)
        case let .cursorVisible(v):
            w.u8(9); w.bool(v)
        case let .deviceDemand(camera, microphone):
            w.u8(10); w.bool(camera); w.bool(microphone)
        case let .uplinkState(camera, microphone):
            w.u8(11); w.bool(camera); w.bool(microphone)
        case let .receiverReport(r):
            w.u8(12); w.u32(r.framesDelivered); w.u32(r.packetsReceived); w.u32(r.packetsLost); w.u32(r.keyframeRequests)
            w.f32(r.excessDelayMs); w.f32(r.rttMs)
        case let .clipboard(s):
            w.u8(13); w.blob(Data(s.utf8))
        case let .bye(reason):
            w.u8(14); w.string(reason)
        case let .hostReport(h):
            w.u8(15); w.f32(h.capturedFPS); w.f32(h.sentFPS); w.f32(h.lostFPS); w.f32(h.encodeMs); w.f32(h.captureGaps)
        }
        return w.data
    }

    public init(decoding data: Data) throws {
        var r = ByteReader(data)
        switch try r.u8() {
        case 1:
            self = .hello(Hello(clientName: try r.string(), appVersion: try r.string(), video: try VideoRequest.decode(from: &r)))
        case 2:
            var welcome = Welcome(hostName: try r.string(), appVersion: try r.string(), udpPort: try r.u16(), sessionToken: try r.blob(),
                                  hasVirtualCamera: try r.bool(), hasVirtualMic: try r.bool())
            if r.remaining >= 1 {
                welcome.extraScreens = try r.u8()
            }
            if r.remaining >= 1 {
                welcome.takesAsks = try r.bool()
            }
            self = .welcome(welcome)
        case 3:
            self = .reject(reason: try r.string())
        case 4:
            self = .input(try InputEvent.decode(from: &r))
        case 5:
            self = .videoRequest(try VideoRequest.decode(from: &r))
        case 6:
            let w = try r.u16(), h = try r.u16(), pw = try r.u16(), ph = try r.u16(), fps = try r.u8()
            guard let codec = VideoCodec(rawValue: try r.u8()) else { throw WireError.malformed }
            var info = StreamInfo(width: w, height: h, displayPointsWidth: pw, displayPointsHeight: ph, fps: fps, codec: codec,
                                  chroma444: try r.bool(), cursorInVideo: try r.bool())
            if r.remaining >= 2 {
                info.displayRefresh = try r.u8()
                info.displayMadeForViewer = try r.bool()
            }
            self = .streamInfo(info)
        case 7:
            self = .requestKeyframe
        case 8:
            self = .cursorShape(CursorShape(id: try r.u64(), hotX: try r.f32(), hotY: try r.f32(), width: try r.f32(), height: try r.f32(), png: try r.blob()))
        case 9:
            self = .cursorVisible(try r.bool())
        case 10:
            self = .deviceDemand(camera: try r.bool(), microphone: try r.bool())
        case 11:
            self = .uplinkState(camera: try r.bool(), microphone: try r.bool())
        case 12:
            self = .receiverReport(ReceiverReport(framesDelivered: try r.u32(), packetsReceived: try r.u32(), packetsLost: try r.u32(),
                                                  keyframeRequests: try r.u32(), excessDelayMs: try r.f32(), rttMs: try r.f32()))
        case 13:
            self = .clipboard(String(decoding: try r.blob(), as: UTF8.self))
        case 14:
            self = .bye(reason: try r.string())
        case 15:
            self = .hostReport(HostReport(capturedFPS: try r.f32(), sentFPS: try r.f32(), lostFPS: try r.f32(), encodeMs: try r.f32(), captureGaps: try r.f32()))
        default:
            throw WireError.unknownType
        }
    }
}
