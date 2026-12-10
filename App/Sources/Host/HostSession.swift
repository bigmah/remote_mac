import AppKit
import CoreMedia
import CoreVideo
import Foundation
import Network
import os
import RemoteMacKit

struct HostConfiguration {
    var accessKey: String
    var hostName: String
    var port: UInt16
    var muteSpeakers: Bool
    /// Announce this Mac on the local network (Bonjour) so viewers can find it by name.
    var advertise = true
}

struct HostSessionStats {
    /// Frames of the screen changing. Passes that only sharpen a still picture are not counted: they
    /// say nothing about how smoothly anything moves.
    var fps: Double = 0
    /// Frames the screen capture delivered, and those of them that never made it through the encoder.
    var capturedFPS: Double = 0
    var lostFPS: Double = 0
    var bitrateMbps: Double = 0
    var targetMbps: Double = 0
    var encodeMs: Double = 0
    var width = 0
    var height = 0
    var rttMs: Double = 0
    /// How often the display being shown refreshes: the most frames per second there can be.
    var displayHz = 0
    /// The display was made for this viewer rather than being this Mac's own.
    var displayMadeForViewer = false
    var cameraActive = false
    var micActive = false
    /// Microphone audio received from the viewer: packets so far and the loudest recent sample (0…1).
    var micPackets = 0
    var micPeak: Float = 0
}

/// One viewer connected to this Mac: owns the control channel, the media transport, screen
/// capture + encoding, input injection and the camera / microphone sinks.
final class HostSession {
    enum Phase { case greeting, hello, awaitingMedia, streaming, closed }

    let id = UUID()
    private(set) var clientName = "Viewer"
    private(set) var phase = Phase.greeting

    /// Handshake finished and the viewer proved it has the access key. Called on the session queue.
    var onAuthenticated: ((HostSession) -> Void)?
    var onClosed: ((HostSession, String?) -> Void)?

    private let control: ControlChannel
    private let queue: DispatchQueue
    private let config: HostConfiguration
    private var keys: SessionKeys?
    private var token = Data()
    private var request = VideoRequest(viewportWidth: 1920, viewportHeight: 1080)
    /// The request the display being shown was chosen for (see `requestForDisplay`). Session queue.
    private var displayRequest: VideoRequest?

    private var transport: MediaTransport?
    private let capturer = ScreenCapturer()
    /// Starting, changing and stopping the capture (and the display it shows) take a moment each and
    /// must happen one after another, in the order they were asked for. Session queue.
    private var captureWork: Task<Void, Never>?
    private let captureQueue = DispatchQueue(label: "remotemac.host.encode", qos: .userInteractive)
    private let injector = InputInjector()
    private let cursorMonitor = CursorMonitor()
    private let muter = SpeakerMuter()
    private let clipboard = ClipboardSync()
    private var activity: NSObjectProtocol?

    // Video — touched on captureQueue unless noted.
    private enum FrameKind {
        /// Fresh from the screen.
        case captured
        /// The newest captured frame again: it was skipped while the encoder was busy.
        case retry
        /// The picture the viewer already has, encoded again so it sharpens (or to carry a keyframe).
        case still
    }

    /// The hardware encoder is pipelined: at high frame rates the next frame goes in before the previous one
    /// is out. A third would only queue behind them — and once frames queue inside an encoder that is near
    /// its limit they never drain, so everything after is late. It waits here instead, where a newer frame
    /// can replace it.
    private static let maxInFlight = 2
    /// Upper bound on re-encodes of one still picture (it normally settles after ~20).
    private static let maxStills = 40
    /// A viewer asking for fewer frames a second than this is watching, not working: it gets exactly what
    /// it asks for, and a display made to fit it while it was working is left alone.
    private static let watchingBelowFPS: UInt8 = 15
    /// The least a viewer can hold the stream to.
    private static let leastBitrate = 250_000

    private let stateLock = UnfairLock()
    private var encoder: VideoEncoder? // guarded by stateLock for cross-queue use
    private var lastFrame: CVPixelBuffer?
    private var lastFrameMicros: UInt64 = 0
    private var lastMotion: Double = 0
    private var lastSubmit: Double = 0
    private var stillsLeft = 0
    private var inFlight = 0 // guarded by stateLock
    private var skippedNewest = false // guarded by stateLock: the newest captured frame is still waiting for the encoder
    private var settledStills = 0 // guarded by stateLock: re-encodes in a row that had nothing left to add
    private var wantKeyframeNow = false // guarded by stateLock
    private var refreshTimer: DispatchSourceTimer?
    private var clientCursor = false
    private var streamInfoSent: StreamInfo?

    // Frame-rate governor (captureQueue): notices when the encoder can't keep up with the frame rate.
    private var governorWindowStart: Double = 0
    private var governorFrames = 0
    private var governorLost = 0
    private var governorLostHistory: [Int] = [] // frames lost in each of the last few one-second windows
    private var governorSlowWindows = 0
    private var governorEncodeTotal: Double = 0 // guarded by stateLock: encode times of captured frames this window
    private var governorEncodeCount = 0 // guarded by stateLock
    // Session queue. The cap, and the viewport it was found for (a smaller picture may manage more).
    private var fpsCap: Int?
    private var fpsCapViewport = 0
    private var fpsRetryAt: Double? // when to try the full frame rate again (the encoder may only have been busy)
    private var fpsRetryInterval: Double = 60
    private var fpsRetriesLeft = 4
    private var fpsRestoredAt: Double = -.infinity
    private var streamFPS = 60 // guarded by stateLock: what the capture is currently asked to deliver

    // Rate control — guarded by stateLock.
    private var bitrate = BitrateController(start: 20_000_000, minimum: 2_000_000, maximum: 40_000_000)
    private var viewerMaxBitrate = 40_000_000
    private var streamMaxBitrate = 40_000_000
    private var lastReport: ReceiverReport? // session queue

    // Audio.
    private let audioPacketizer = PCMPacketizer(channels: 2)
    private let micJitter = AudioJitterBuffer(channels: 1, targetMs: 25)
    private lazy var micOutput = AudioDeviceOutput(source: micJitter)

    // Camera uplink.
    private let cameraQueue = DispatchQueue(label: "remotemac.host.camera", qos: .userInitiated)
    private var cameraDecoder: VideoDecoder?
    private let cameraFeeder = VirtualCameraFeeder()
    /// Whether an app here had the virtual camera open, the last time the camera's queue asked.
    private let cameraWanted = OSAllocatedUnfairLock(initialState: false)
    private var uplinkCamera = false
    private var uplinkMic = false

    // Stats (guarded by stateLock).
    private var statFrames = 0
    private var statCaptured = 0
    private var statLost = 0
    private var statGaps = 0
    private var captureSpacing: Double = 0 // captureQueue: seconds between the last two captured frames
    private var statBytes = 0
    private var statEncode = RollingStat(capacity: 120)
    private var statWindowStart = Clock.now()
    private var _stats = HostSessionStats()
    private var statusTimer: DispatchSourceTimer?
    private var lastDemand: (camera: Bool, mic: Bool)?

    init(connection: NWConnection, queue: DispatchQueue, config: HostConfiguration) {
        self.queue = queue
        self.config = config
        control = ControlChannel(connection: connection, queue: queue)
    }

    var stats: HostSessionStats { stateLock.withLock { _stats } }

    // MARK: Handshake

    func start() {
        control.onFrame = { [weak self] frame in self?.handleFrame(frame) }
        control.onClosed = { [weak self] reason in
            guard let self else { return }
            let text: String?
            switch reason {
            case .local: text = nil
            case .remoteClosed: text = "Viewer disconnected"
            case .authenticationFailed: text = "Wrong access key"
            case .protocolViolation: text = "Protocol error"
            case let .network(m): text = m
            }
            self.teardown(reason: text)
        }
        control.start()
        // Don't let half-open connections linger.
        queue.asyncAfter(deadline: .now() + 8) { [weak self] in
            guard let self, self.phase != .streaming, self.phase != .closed else { return }
            self.close(reason: "Handshake timed out")
        }
    }

    private func handleFrame(_ frame: Data) {
        switch phase {
        case .greeting:
            guard let clientNonce = try? Handshake.parseGreeting(frame) else {
                control.close(.protocolViolation)
                return
            }
            let hostNonce = Handshake.randomNonce()
            let keys = SessionKeys.derive(accessKey: config.accessKey, clientNonce: clientNonce, hostNonce: hostNonce, role: .host)
            self.keys = keys
            control.sendPlainThenInstallKeys(Handshake.greeting(nonce: hostNonce), keys: keys)
            phase = .hello
        case .hello:
            // Reaching here at all means the frame decrypted, i.e. the viewer holds the access key.
            guard case let .hello(hello)? = try? ControlMessage(decoding: frame) else {
                control.close(.protocolViolation)
                return
            }
            clientName = hello.clientName
            request = hello.video
            token = Handshake.randomNonce()
            phase = .awaitingMedia
            onAuthenticated?(self)
            control.send(.welcome(Welcome(hostName: config.hostName, appVersion: AppInfo.version, udpPort: config.port, sessionToken: token,
                                          hasVirtualCamera: VirtualCameraFeeder.isAvailable, hasVirtualMic: VirtualMic.isAvailable)))
        case .awaitingMedia, .streaming:
            guard let message = try? ControlMessage(decoding: frame) else { return }
            handle(message)
        case .closed:
            break
        }
    }

    /// Offer a fresh UDP flow to this session. Returns true if its first datagram proves it
    /// belongs to this viewer, in which case the session takes the connection over.
    func acceptMedia(connection: NWConnection, firstDatagram: Data) -> Bool {
        guard phase == .awaitingMedia, let keys else { return false }
        let probe = Opener(key: keys.receive, channel: 1, enforceOrder: false)
        guard let plain = try? probe.open(firstDatagram), plain.count == 1 + token.count, plain.first == 6, plain.dropFirst() == token else { return false }
        let link = UDPLink(connection: connection, queue: queue)
        link.onFailed = { [weak self] message in self?.close(reason: "Media connection failed: \(message)") }
        let transport = MediaTransport(link: link, keys: keys, queue: queue)
        self.transport = transport
        transport.onVideoFrame = { [weak self] frame in self?.handleCameraFrame(frame.data) }
        transport.onNeedKeyframe = { [weak self] in self?.control.send(.requestKeyframe) }
        transport.onAudio = { [weak self] seq, _, payload in
            guard let self else { return }
            self.micJitter.push(seq: seq, int16: payload)
            var peak: Int16 = 0
            payload.withUnsafeBytes { raw in
                for sample in raw.bindMemory(to: Int16.self) { peak = max(peak, sample == .min ? .max : abs(sample)) }
            }
            self.stateLock.withLock {
                self._stats.micPackets += 1
                self._stats.micPeak = max(self._stats.micPeak * 0.98, Float(peak) / 32767)
            }
        }
        link.start()
        transport.start()
        for _ in 0..<3 { transport.sendSessionPacket(kind: 7, payload: Data()) }
        phase = .streaming
        beginStreaming()
        return true
    }

    // MARK: Control messages

    private func handle(_ message: ControlMessage) {
        switch message {
        case let .input(event):
            injector.handle(event)
        case .requestKeyframe:
            forceKeyframe()
        case let .videoRequest(r):
            guard r != request else { return }
            // A different picture may manage a frame rate the old one could not: let it try again.
            let viewport = Int(r.viewportWidth) * Int(r.viewportHeight)
            if fpsCap != nil, r.maxFPS != request.maxFPS || r.prefer444 != request.prefer444 || r.maxLongEdge != request.maxLongEdge
                || r.display != request.display || viewport * 10 < fpsCapViewport * 9 {
                fpsCap = nil
                fpsRetryAt = nil
                fpsRetryInterval = 60
                fpsRetriesLeft = 4
            }
            request = r
            let ceiling = max(HostSession.leastBitrate, Int(r.maxBitrateKbps) * 1000)
            let raised: Bool = stateLock.withLock {
                guard ceiling > viewerMaxBitrate else { return false }
                // The viewer has gone from watching to working (a tile opened up): the stream starts over,
                // as a new one does, instead of climbing from where a small picture left it. Refined once
                // the new picture's size is known.
                viewerMaxBitrate = ceiling
                streamMaxBitrate = ceiling
                bitrate = HostSession.freshBitrate(maximum: ceiling)
                return true
            }
            if !raised { setBitrateCeiling(viewer: ceiling) }
            reconfigureCapture()
        case let .receiverReport(r):
            handleReport(r)
        case let .uplinkState(camera, microphone):
            setUplink(camera: camera, microphone: microphone)
        case let .clipboard(text):
            DispatchQueue.main.async { [clipboard] in clipboard.apply(text) }
        case .bye:
            close(reason: "Viewer disconnected")
        default:
            break
        }
    }

    // MARK: Streaming

    private func enqueueCaptureWork(_ work: @escaping () async -> Void) {
        let previous = captureWork
        captureWork = Task {
            await previous?.value
            await work()
        }
    }

    private func captureConfig() -> ScreenCapturer.Config {
        var maxW = Int(request.viewportWidth), maxH = Int(request.viewportHeight)
        if request.maxLongEdge > 0 {
            // Cap the long edge, keeping the viewport's aspect ratio.
            let long = max(maxW, maxH)
            if long > Int(request.maxLongEdge) {
                let f = Double(request.maxLongEdge) / Double(long)
                maxW = Int(Double(maxW) * f)
                maxH = Int(Double(maxH) * f)
            }
        }
        clientCursor = request.clientSideCursor && CursorMonitor.isSupported
        // A viewer that asks for a few frames a second (a tile among many) gets a few; one that is not
        // looking at all gets the picture kept up to date and no more.
        let wanted = request.maxFPS < HostSession.watchingBelowFPS ? max(Int(request.maxFPS), 1) : min(Int(request.maxFPS), 120)
        let fps = request.idle ? 1 : min(wanted, fpsCap ?? 120)
        stateLock.withLock { streamFPS = fps }
        return ScreenCapturer.Config(maxWidth: maxW, maxHeight: maxH, fps: fps, showCursor: !clientCursor,
                                     pixelFormat: request.prefer444 ? kCVPixelFormatType_32BGRA : kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange)
    }

    /// The most the stream may use: what the viewer allows, and no more than this picture can put to use.
    private func setBitrateCeiling(viewer: Int? = nil, stream: Int? = nil) {
        let (current, encoder): (Int, VideoEncoder?) = stateLock.withLock {
            if let viewer { viewerMaxBitrate = viewer }
            if let stream { streamMaxBitrate = stream }
            bitrate.setMaximum(min(viewerMaxBitrate, streamMaxBitrate))
            return (bitrate.current, self.encoder)
        }
        encoder?.setBitrate(current)
    }

    /// Enough for fast-scrolling text to stay clean at this size and frame rate: about 0.2 bits per pixel
    /// per frame at 60 fps. Frames that follow each other more closely differ less, so 120 fps needs
    /// well under twice that. A still screen uses a small fraction of it either way.
    static func bitrateCeiling(width: Int, height: Int, fps: Int) -> Int {
        let perSecond = Double(width * height) * 0.2 * 60
        let rateFactor = fps > 60 ? 1.35 : max(0.6, Double(fps) / 60)
        return max(8_000_000, Int(perSecond * rateFactor))
    }

    /// A rate controller for a stream that may use up to `maximum`, starting where a new stream starts.
    private static func freshBitrate(maximum: Int) -> BitrateController {
        BitrateController(start: min(20_000_000, maximum), minimum: min(2_000_000, maximum), maximum: maximum)
    }

    /// The request to choose the display by. A viewer that goes from working to watching keeps the
    /// display that was made to fit it: it is the desktop it will come back to.
    private func requestForDisplay() -> VideoRequest {
        if request.maxFPS >= HostSession.watchingBelowFPS || displayRequest == nil { displayRequest = request }
        return displayRequest ?? request
    }

    private func beginStreaming() {
        activity = ProcessInfo.processInfo.beginActivity(options: [.userInitiated, .idleDisplaySleepDisabled, .latencyCritical],
                                                         reason: "RemoteMac session with \(clientName)")
        stateLock.withLock {
            viewerMaxBitrate = max(HostSession.leastBitrate, Int(request.maxBitrateKbps) * 1000)
            streamMaxBitrate = viewerMaxBitrate // refined once the stream's size is known
            bitrate = HostSession.freshBitrate(maximum: viewerMaxBitrate)
        }
        injector.wakeDisplay() // a sleeping display captures as black
        if config.muteSpeakers { muter.mute() }

        capturer.onFrame = { [weak self] buffer, micros in
            // Hop to our own queue so capture, idle refresh and encoder rebuilds are serialised.
            self?.captureQueue.async { self?.submit(buffer, captureMicros: micros, kind: .captured) }
        }
        audioPacketizer.onPacket = { [weak self] data, timestamp in self?.transport?.sendAudio(data, timestamp: timestamp) }
        capturer.onAudio = { [weak self] sample in self?.handleSystemAudio(sample) }
        capturer.onStopped = { [weak self] error in
            self?.queue.async { self?.close(reason: "Screen capture stopped: \(error?.localizedDescription ?? "unknown")") }
        }

        let config = captureConfig()
        let request = requestForDisplay()
        let session = id
        enqueueCaptureWork { [weak self] in
            guard let self else { return }
            do {
                // Which display the viewer sees: this Mac's own, or one made to fit the viewer.
                let displayID = await HostDisplayManager.shared.prepare(for: request, session: session)
                let geometry = try await self.capturer.start(config: config, displayID: displayID)
                self.queue.async {
                    self.injector.setDisplayBounds(geometry.bounds)
                    Log.info("capture started \(geometry.streamWidth)x\(geometry.streamHeight) for \(self.clientName)")
                }
            } catch {
                self.queue.async {
                    self.control.send(.bye(reason: "Screen Recording permission is needed on the host"))
                    self.close(reason: "Screen capture failed: \(error.localizedDescription)")
                }
            }
        }

        DispatchQueue.main.async { [weak self] in
            guard let self else { return }
            self.cursorMonitor.onShape = { [weak self] shape in
                guard let self, self.clientCursor else { return }
                self.control.send(.cursorShape(shape))
            }
            self.cursorMonitor.start()
            self.clipboard.start { [weak self] text in self?.control.send(.clipboard(text)) }
        }

        // Idle refresh: once the screen stops changing, keep re-encoding the last frame until the encoder has
        // nothing left to add, so text sharpens up to full quality instead of staying at "motion" quality.
        let refresh = DispatchSource.makeTimerSource(queue: captureQueue)
        refresh.schedule(deadline: .now() + .milliseconds(100), repeating: .milliseconds(30), leeway: .milliseconds(3))
        refresh.setEventHandler { [weak self] in self?.idleTick() }
        refresh.resume()
        refreshTimer = refresh

        let status = DispatchSource.makeTimerSource(queue: queue)
        status.schedule(deadline: .now() + .milliseconds(250), repeating: .milliseconds(250), leeway: .milliseconds(50))
        status.setEventHandler { [weak self] in self?.statusTick() }
        status.resume()
        statusTimer = status

        if let feed = VirtualMic.device(uid: VirtualMic.feedUID) {
            _ = micOutput.start(deviceID: feed)
        }
    }

    private func reconfigureCapture() {
        let config = captureConfig()
        let request = requestForDisplay()
        let session = id
        enqueueCaptureWork { [weak self] in
            guard let self else { return }
            // A display made for the viewer follows its window.
            var restart = false
            let displayID = await HostDisplayManager.shared.prepare(for: request, session: session) {
                // The desktop is moving to another display: the capture can't follow it across.
                await self.capturer.stop()
                restart = true
            }
            var geometry: ScreenCapturer.Geometry?
            if restart {
                do {
                    geometry = try await self.capturer.start(config: config, displayID: displayID)
                } catch {
                    self.queue.async { self.close(reason: "Screen capture failed: \(error.localizedDescription)") }
                    return
                }
            } else {
                geometry = try? await self.capturer.update(config: config, displayID: displayID)
            }
            if let geometry {
                self.queue.async { self.injector.setDisplayBounds(geometry.bounds) }
            }
            self.captureQueue.async {
                // Before the first encoder exists there is nothing to change: it will be built to the request.
                guard var info = self.streamInfoSent, let encoder = self.stateLock.withLock({ self.encoder }) else { return }
                if info.cursorInVideo == self.clientCursor || encoder.settings.chroma444 != self.request.prefer444 {
                    // Chroma / cursor mode changed even if the size didn't: force a new encoder.
                    self.discardEncoder()
                    if let frame = self.lastFrame { self.submit(frame, captureMicros: Clock.nowMicros(), kind: .still) }
                    return
                }
                // Same picture: no new encoder, but the viewer should know what changed around it — the
                // frame rate, or the display behind the picture. (A picture of a new size announces
                // itself with its first frame.)
                let rateChanged = info.fps != UInt8(clamping: config.fps)
                info.fps = UInt8(clamping: config.fps)
                if let g = self.capturer.geometry, g.streamWidth == Int(info.width), g.streamHeight == Int(info.height) {
                    self.describeDisplay(g, in: &info)
                }
                guard info != self.streamInfoSent else { return }
                self.streamInfoSent = info
                self.control.send(.streamInfo(info))
                if rateChanged {
                    self.setBitrateCeiling(stream: HostSession.bitrateCeiling(width: Int(info.width), height: Int(info.height), fps: config.fps))
                }
            }
        }
    }

    private func describeDisplay(_ g: ScreenCapturer.Geometry, in info: inout StreamInfo) {
        info.displayPointsWidth = UInt16(clamping: Int(g.bounds.width))
        info.displayPointsHeight = UInt16(clamping: Int(g.bounds.height))
        info.displayRefresh = UInt8(clamping: Int(g.refreshRate.rounded()))
        info.displayMadeForViewer = g.displayID == HostDisplayManager.currentID
    }

    /// Session queue. The encoder cannot keep up with the frames it is being given: go down to the next
    /// rate that divides the display's refresh evenly (120 → 60 → 40 → 30 on a 120 Hz display), so that
    /// frames arrive evenly spaced instead of being skipped here and there.
    private func lowerFrameRate() {
        guard phase == .streaming else { return }
        let refresh = capturer.geometry?.refreshRate ?? 60
        let current = min(Double(stateLock.withLock { streamFPS }), refresh)
        let divisor = max(1, Int((refresh / max(current, 1)).rounded())) + 1
        let next = Int((refresh / Double(divisor)).rounded())
        guard next >= 24 else { return }
        fpsCap = next
        fpsCapViewport = Int(request.viewportWidth) * Int(request.viewportHeight)
        // Something else may just have been using the encoder (a video call, an export): try the full rate
        // again later — a few times, less and less often, then accept that this is what the hardware does.
        let now = Clock.now()
        fpsRetryInterval = now - fpsRestoredAt < 20 ? min(fpsRetryInterval * 3, 900) : 60
        fpsRetryAt = fpsRetriesLeft > 0 ? now + fpsRetryInterval : nil
        Log.info("encoder can't sustain \(Int(current)) fps at this size: streaming at \(next) fps")
        reconfigureCapture()
    }

    /// Session queue, from the status timer.
    private func retryFullFrameRateIfDue(now: Double) {
        guard fpsCap != nil, let at = fpsRetryAt, now >= at else { return }
        fpsCap = nil
        fpsRetryAt = nil
        fpsRetriesLeft -= 1
        fpsRestoredAt = now
        Log.info("trying the full frame rate again")
        reconfigureCapture()
    }

    /// Tear the encoder down. Never while holding `stateLock`: invalidating waits for the encoder's output
    /// callback to finish, and that callback takes the lock.
    private func discardEncoder() {
        let old: VideoEncoder? = stateLock.withLock {
            let e = encoder
            encoder = nil
            return e
        }
        old?.invalidate()
    }

    /// Runs on captureQueue.
    private func submit(_ buffer: CVPixelBuffer, captureMicros: UInt64, kind: FrameKind) {
        guard phase == .streaming, let transport else { return }
        let width = CVPixelBufferGetWidth(buffer), height = CVPixelBufferGetHeight(buffer)
        let now = Clock.now()
        if kind == .captured {
            // If the frame before this one is still waiting for the encoder, it never will go in: it is lost.
            let lost = stateLock.withLock { skippedNewest }
            governorTick(now: now, lost: lost)
            // The screen was changing on every frame and then missed a beat: the host's own display (or
            // the capture) stuttered, which no amount of care further along can undo.
            let spacing = lastFrameMicros > 0 ? Double(captureMicros &- lastFrameMicros) / 1e6 : 0
            let interval = 1 / max(1, min(Double(stateLock.withLock { streamFPS }), capturer.geometry?.refreshRate ?? 60))
            let gap = captureSpacing > 0 && captureSpacing < interval * 1.4 && spacing > interval * 1.7 && spacing < 0.05
            captureSpacing = spacing
            stateLock.withLock {
                statCaptured += 1
                if lost { statLost += 1 }
                if gap { statGaps += 1 }
            }
            lastFrame = buffer
            lastFrameMicros = captureMicros
            lastMotion = now
            stillsLeft = HostSession.maxStills
        }

        var current: VideoEncoder? = stateLock.withLock { encoder }
        if current == nil || current!.settings.width != width || current!.settings.height != height {
            current?.invalidate()
            let fps = stateLock.withLock { streamFPS }
            let ceiling = HostSession.bitrateCeiling(width: width, height: height, fps: fps)
            let startBitrate: Int = stateLock.withLock {
                streamMaxBitrate = ceiling
                bitrate.setMaximum(min(viewerMaxBitrate, ceiling))
                return bitrate.current
            }
            let settings = EncoderSettings(width: width, height: height, fps: fps, bitrate: startBitrate, codec: .hevc, chroma444: request.prefer444)
            guard let fresh = try? VideoEncoder(settings: settings) else {
                Log.error("could not create encoder for \(width)x\(height)")
                return
            }
            // A re-encode this small means the encoder has nothing left to add: the picture is as sharp as it gets.
            let settledBytes = width * height / 2300 + 300
            fresh.onEncoded = { [weak self, weak transport] frame in
                guard let self else { return }
                transport?.sendVideoFrame(frame.payload, keyframe: frame.keyframe)
                let retry = self.stateLock.withLock { () -> Bool in
                    self.inFlight = max(0, self.inFlight - 1)
                    if !frame.still { self.statFrames += 1 }
                    self.statBytes += frame.payload.count
                    self.statEncode.add(frame.encodeMillis)
                    if frame.still {
                        self.settledStills = frame.payload.count <= settledBytes ? self.settledStills + 1 : 0
                    } else {
                        self.governorEncodeTotal += frame.encodeMillis
                        self.governorEncodeCount += 1
                    }
                    return self.skippedNewest
                }
                if retry { self.captureQueue.async { self.retrySkipped() } }
            }
            fresh.onDropped = { [weak self] in
                guard let self else { return }
                let retry = self.stateLock.withLock { () -> Bool in
                    self.inFlight = max(0, self.inFlight - 1)
                    self.statLost += 1
                    return self.skippedNewest
                }
                if retry { self.captureQueue.async { self.retrySkipped() } }
            }
            stateLock.withLock {
                encoder = fresh
                inFlight = 0
                settledStills = 0
            }
            current = fresh
            var info = StreamInfo(width: UInt16(clamping: width), height: UInt16(clamping: height),
                                  displayPointsWidth: UInt16(clamping: width), displayPointsHeight: UInt16(clamping: height),
                                  fps: UInt8(clamping: fps), codec: .hevc, chroma444: fresh.chroma444, cursorInVideo: !clientCursor)
            if let g = capturer.geometry { describeDisplay(g, in: &info) }
            streamInfoSent = info
            control.send(.streamInfo(info))
            Log.info("encoder \(width)x\(height) @\(fps) 4:4:4=\(fresh.chroma444) bitrate=\(startBitrate / 1000) kbps (up to \(min(stateLock.withLock { viewerMaxBitrate }, ceiling) / 1000))")
        }
        guard let encoder = current else { return }

        // If the encoder is falling behind, skip this frame rather than queueing latency. The newest skipped
        // frame goes in as soon as there is room (see retrySkipped).
        let busy = stateLock.withLock { () -> Bool in
            if inFlight >= HostSession.maxInFlight {
                if kind != .still { skippedNewest = true }
                return true
            }
            inFlight += 1
            if kind != .still {
                skippedNewest = false
                settledStills = 0
            }
            wantKeyframeNow = false // a requested keyframe rides on whatever is encoded next
            return false
        }
        if busy { return }
        lastSubmit = now
        if !encoder.encode(buffer, captureTimeMicros: captureMicros, still: kind == .still) {
            stateLock.withLock { inFlight = max(0, inFlight - 1) }
        }
    }

    /// Runs on captureQueue, when the encoder has finished a frame while the newest one was waiting.
    private func retrySkipped() {
        guard stateLock.withLock({ skippedNewest }), let frame = lastFrame else { return }
        submit(frame, captureMicros: lastFrameMicros, kind: .retry)
    }

    /// Runs on captureQueue for every captured frame, to notice a frame rate the encoder can't sustain at
    /// this picture size. Two signs: frames being lost second after second (the odd one is harmless), and
    /// frames spending well over a frame interval inside the encoder, which means they are queueing in it.
    private func governorTick(now: Double, lost: Bool) {
        if governorWindowStart == 0 { governorWindowStart = now }
        governorFrames += 1
        if lost { governorLost += 1 }
        let elapsed = now - governorWindowStart
        guard elapsed >= 1 else { return }
        let (encodeTotal, encodeCount): (Double, Int) = stateLock.withLock {
            defer {
                governorEncodeTotal = 0
                governorEncodeCount = 0
            }
            return (governorEncodeTotal, governorEncodeCount)
        }
        let interval = elapsed / Double(governorFrames) * 1000
        let slow = governorFrames >= 20 && encodeCount >= 20 && encodeTotal / Double(encodeCount) > interval * 1.6
        governorSlowWindows = slow ? governorSlowWindows + 1 : 0
        governorLostHistory.append(governorLost)
        if governorLostHistory.count > 10 { governorLostHistory.removeFirst() }
        governorWindowStart = now
        governorFrames = 0
        governorLost = 0

        let persistent = governorLostHistory.count >= 2 && governorLostHistory.suffix(2).allSatisfy { $0 >= 2 }
        let chronic = governorLostHistory.reduce(0, +) >= 6 && governorLostHistory.filter { $0 > 0 }.count >= 4
        if persistent || chronic || governorSlowWindows >= 2 {
            governorLostHistory.removeAll()
            governorSlowWindows = 0
            queue.async { [weak self] in self?.lowerFrameRate() }
        }
    }

    /// Runs on captureQueue.
    private func idleTick() {
        guard phase == .streaming, let frame = lastFrame else { return }
        let (keyNow, encoderIdle, settled) = stateLock.withLock { (wantKeyframeNow, inFlight == 0, settledStills) }
        let now = Clock.now()
        if keyNow {
            // A keyframe was requested while the screen is static: nothing else would carry it.
            if now - lastSubmit > 0.03 { submit(frame, captureMicros: Clock.nowMicros(), kind: .still) }
            return
        }
        // The screen has stopped changing: encode the same picture again, one at a time, until the encoder
        // has nothing left to add. This is what brings text from "motion" quality to pin sharp.
        // (Not for a viewer that is not looking: it will ask for a keyframe when it is.)
        guard !request.idle, stillsLeft > 0, encoderIdle, now - lastMotion > 0.1 else { return }
        if settled >= 2 {
            stillsLeft = 0
            return
        }
        stillsLeft -= 1
        submit(frame, captureMicros: Clock.nowMicros(), kind: .still)
    }

    private func forceKeyframe() {
        stateLock.withLock {
            encoder?.requestKeyframe()
            wantKeyframeNow = true
        }
    }

    private func handleSystemAudio(_ sample: CMSampleBuffer) {
        // (A viewer showing this Mac as one tile among many, or not looking, asks for no sound.)
        guard phase == .streaming, request.systemAudio, !request.idle else { return }
        try? sample.withAudioBufferList { list, _ in
            guard let format = sample.formatDescription?.audioStreamBasicDescription else { return }
            let frames = sample.numSamples
            guard frames > 0 else { return }
            if format.mFormatFlags & kAudioFormatFlagIsNonInterleaved != 0 {
                let planes: [UnsafePointer<Float>] = list.compactMap { $0.mData.map { UnsafePointer($0.assumingMemoryBound(to: Float.self)) } }
                audioPacketizer.append(planar: planes, frames: frames)
            } else if let data = list.first?.mData, format.mChannelsPerFrame == 2 {
                audioPacketizer.append(interleaved: data.assumingMemoryBound(to: Float.self), frames: frames)
            }
        }
    }

    // MARK: Uplink (viewer camera + microphone)

    private func setUplink(camera: Bool, microphone: Bool) {
        if camera != uplinkCamera {
            uplinkCamera = camera
            cameraQueue.async { [self] in
                if camera {
                    cameraFeeder.start()
                } else {
                    cameraFeeder.stop()
                    cameraDecoder?.invalidate()
                    cameraDecoder = nil
                }
            }
        }
        if microphone != uplinkMic {
            uplinkMic = microphone
            if !microphone { micJitter.reset() }
        }
        stateLock.withLock {
            _stats.cameraActive = camera
            _stats.micActive = microphone
        }
    }

    private func handleCameraFrame(_ payload: Data) {
        cameraQueue.async { [self] in
            if cameraDecoder == nil {
                let decoder = VideoDecoder(outputPixelFormat: kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange)
                decoder.onDecoded = { [weak self] frame in
                    self?.cameraQueue.async { self?.cameraFeeder.send(frame.pixelBuffer) }
                }
                decoder.onFailure = { [weak self] in
                    self?.transport?.resyncIncomingVideo()
                    self?.control.send(.requestKeyframe)
                }
                cameraDecoder = decoder
            }
            if !cameraFeeder.start() { return } // extension not installed: nothing to feed
            cameraDecoder?.decode(payload)
        }
    }

    // MARK: Feedback

    private func handleReport(_ r: ReceiverReport) {
        defer { lastReport = r }
        guard let last = lastReport else { return }
        let received = Double(r.packetsReceived &- last.packetsReceived)
        let lost = Double(r.packetsLost &- last.packetsLost)
        let loss = received + lost > 20 ? lost / (received + lost) : 0
        let (newRate, encoder): (Int?, VideoEncoder?) = stateLock.withLock {
            _stats.rttMs = Double(r.rttMs)
            return (bitrate.update(lossFraction: loss, excessDelayMs: Double(r.excessDelayMs), now: Clock.now()), self.encoder)
        }
        if let newRate { encoder?.setBitrate(newRate) }
    }

    private func statusTick() {
        guard phase == .streaming else { return }
        if let transport, transport.silence > 6 {
            close(reason: "Viewer stopped responding")
            return
        }
        let now = Clock.now()
        retryFullFrameRateIfDue(now: now)
        let geometry = capturer.geometry
        let madeForViewer = geometry.map { $0.displayID == HostDisplayManager.currentID } ?? false
        let report: HostReport? = stateLock.withLock {
            let dt = now - statWindowStart
            guard dt >= 1 else { return nil }
            defer {
                statCaptured = 0
                statLost = 0
                statGaps = 0
            }
            let report = HostReport(capturedFPS: Float(Double(statCaptured) / dt), sentFPS: Float(Double(statFrames) / dt), lostFPS: Float(Double(statLost) / dt),
                                    encodeMs: Float(statEncode.percentile(0.5)), captureGaps: Float(Double(statGaps) / dt))
            do {
                _stats.fps = Double(statFrames) / dt
                _stats.capturedFPS = Double(statCaptured) / dt
                _stats.lostFPS = Double(statLost) / dt
                _stats.bitrateMbps = Double(statBytes) * 8 / dt / 1e6
                _stats.encodeMs = statEncode.percentile(0.5)
                _stats.targetMbps = Double(bitrate.current) / 1e6
                _stats.width = encoder?.settings.width ?? 0
                _stats.height = encoder?.settings.height ?? 0
                if let geometry {
                    _stats.displayHz = Int(geometry.refreshRate.rounded())
                    _stats.displayMadeForViewer = madeForViewer
                }
                statFrames = 0
                statBytes = 0
                statWindowStart = now
            }
            return report
        }
        if let report { control.send(.hostReport(report)) }
        // Tell the viewer when an app here opens (or closes) the virtual camera / microphone,
        // so it can switch its real devices on only while they are wanted.
        // Asking about the camera closes its feed for a moment, which is its queue's to do: this
        // has what that found the last time.
        cameraQueue.async { [self] in
            let wanted = cameraFeeder.isWanted()
            cameraWanted.withLock { $0 = wanted }
        }
        let demand = (camera: cameraWanted.withLock { $0 }, mic: VirtualMic.isInUse)
        if lastDemand == nil || lastDemand! != demand {
            lastDemand = demand
            control.send(.deviceDemand(camera: demand.camera, microphone: demand.mic))
        }
    }

    // MARK: Teardown

    func close(reason: String?) {
        queue.async { [self] in
            guard phase != .closed else { return }
            if let reason { control.send(.bye(reason: reason)) }
            // Give the bye a moment to leave before the socket closes.
            queue.asyncAfter(deadline: .now() + .milliseconds(50)) { [self] in control.close(.local) }
            teardown(reason: reason)
        }
    }

    private func teardown(reason: String?) {
        guard phase != .closed else { return }
        let wasStreaming = phase == .streaming
        phase = .closed
        refreshTimer?.cancel()
        refreshTimer = nil
        statusTimer?.cancel()
        statusTimer = nil
        transport?.close()
        transport = nil
        if wasStreaming {
            injector.releaseAll()
            muter.restore()
            micOutput.stop()
            let capturer = capturer
            let session = id
            enqueueCaptureWork {
                await capturer.stop()
                await HostDisplayManager.shared.release(session: session)
            }
            captureQueue.async { [self] in
                discardEncoder()
                lastFrame = nil
            }
            cameraQueue.async { [self] in
                cameraFeeder.stop()
                cameraDecoder?.invalidate()
                cameraDecoder = nil
            }
            DispatchQueue.main.async { [self] in
                cursorMonitor.stop()
                clipboard.stop()
            }
        }
        if let activity {
            ProcessInfo.processInfo.endActivity(activity)
            self.activity = nil
        }
        onClosed?(self, reason)
    }
}

/// Listens for viewers, authenticates them and runs at most one session at a time.
final class HostServer {
    enum Event {
        case listening(port: UInt16)
        case stopped
        case failed(String)
        case clientConnected(String)
        case clientDisconnected(String?)
    }

    /// Delivered on the main queue.
    var onEvent: ((Event) -> Void)?

    private let queue = DispatchQueue(label: "remotemac.host.net", qos: .userInteractive)
    private var tcp: NWListener?
    private var udp: NWListener?
    private var config: HostConfiguration?
    private var active: HostSession?
    private var pending: [UUID: HostSession] = [:]

    var currentStats: HostSessionStats? { queue.sync { active?.stats } }

    func start(config: HostConfiguration) {
        queue.async { [self] in
            stopLocked()
            self.config = config
            do {
                let port = NWEndpoint.Port(rawValue: config.port) ?? .any
                let tcp = try NWListener(using: ControlChannel.tcpParameters(), on: port)
                if config.advertise { tcp.service = NWListener.Service(name: config.hostName, type: RemoteMacService.bonjourType) }
                tcp.newConnectionHandler = { [weak self] connection in self?.accept(connection) }
                tcp.stateUpdateHandler = { [weak self] state in
                    switch state {
                    case .ready:
                        self?.emit(.listening(port: tcp.port?.rawValue ?? config.port))
                    case let .failed(error):
                        self?.emit(.failed(error.localizedDescription))
                    default:
                        break
                    }
                }
                let udp = try NWListener(using: UDPLink.parameters(), on: port)
                udp.newConnectionHandler = { [weak self] connection in self?.acceptMedia(connection) }
                tcp.start(queue: queue)
                udp.start(queue: queue)
                self.tcp = tcp
                self.udp = udp
            } catch {
                emit(.failed(error.localizedDescription))
            }
        }
    }

    func stop() {
        queue.async { [self] in
            stopLocked()
            emit(.stopped)
        }
    }

    func disconnectClient() {
        queue.async { [self] in active?.close(reason: "Disconnected by the host") }
    }

    private func stopLocked() {
        tcp?.cancel()
        udp?.cancel()
        tcp = nil
        udp = nil
        active?.close(reason: "Host stopped sharing")
        active = nil
        for s in pending.values { s.close(reason: nil) }
        pending.removeAll()
    }

    private func emit(_ event: Event) {
        DispatchQueue.main.async { [weak self] in self?.onEvent?(event) }
    }

    private func accept(_ connection: NWConnection) {
        guard let config, pending.count < 8 else {
            connection.cancel()
            return
        }
        let session = HostSession(connection: connection, queue: queue, config: config)
        pending[session.id] = session
        session.onAuthenticated = { [weak self] s in
            guard let self else { return }
            self.pending.removeValue(forKey: s.id)
            // One controller at a time: the newest authenticated viewer wins.
            self.active?.close(reason: "Another viewer connected")
            self.active = s
            self.emit(.clientConnected(s.clientName))
        }
        session.onClosed = { [weak self] s, reason in
            guard let self else { return }
            self.pending.removeValue(forKey: s.id)
            if self.active === s {
                self.active = nil
                self.emit(.clientDisconnected(reason))
            }
        }
        session.start()
    }

    private func acceptMedia(_ connection: NWConnection) {
        var adopted = false
        connection.start(queue: queue)
        connection.receiveMessage { [weak self] data, _, _, _ in
            guard let self, let data, let session = self.active, session.acceptMedia(connection: connection, firstDatagram: data) else {
                connection.cancel()
                return
            }
            adopted = true
        }
        // Flows that never send anything valid are dropped.
        queue.asyncAfter(deadline: .now() + 5) {
            if !adopted { connection.cancel() }
        }
    }
}

enum AppInfo {
    static var version: String { Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String ?? "dev" }
}
