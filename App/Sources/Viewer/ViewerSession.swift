import AppKit
import AVFoundation
import Combine
import CoreMedia
import Foundation
import Network
import RemoteMacKit

enum DeviceMode: String, CaseIterable, Identifiable {
    /// On only while an app on the host is actually using the virtual device.
    case auto
    case on
    case off
    var id: String { rawValue }
    var label: String {
        switch self {
        case .auto: return "Automatic"
        case .on: return "Always On"
        case .off: return "Off"
        }
    }
}

enum StreamQuality: String, CaseIterable, Identifiable {
    case fast, balanced, sharp
    var id: String { rawValue }
    var label: String {
        switch self {
        case .fast: return "Fastest (1080p)"
        case .balanced: return "Balanced (1440p)"
        case .sharp: return "Sharpest (Pixel for Pixel)"
        }
    }
    var maxLongEdge: UInt16 {
        switch self {
        case .fast: return 1920
        case .balanced: return 2560
        case .sharp: return 0
        }
    }
}

struct ViewerSettings {
    /// Frame-rate choice meaning "as many as this display can show" (120 on a ProMotion display).
    static let automaticFPS = 0

    var quality: StreamQuality = .sharp
    var maxFPS: Int = ViewerSettings.automaticFPS
    /// Ceiling only: the host uses what the picture needs and the network allows.
    var maxBitrateMbps: Int = 120
    var chroma444 = false
    var echoCancellation = true
    var cameraMode: DeviceMode = .auto
    var micMode: DeviceMode = .auto
    var playAudio = true
    /// Hold frames to an even schedule a few milliseconds behind, instead of showing each at the first
    /// refresh after it happens to arrive (see `FramePacer`).
    var smoothPlayout = true
    /// Which of the host's displays to be shown: one made to fit this window when the host has no
    /// monitor of its own (the default), always one made to fit, or always the host's own.
    var display: RemoteDisplayChoice = .automatic
    /// Watch without controlling: nothing typed or clicked here is sent.
    var viewOnly = false
    var syncClipboard = true
    var cameraDeviceID: String?
}

/// Everything here about frames is about the glass of this Mac's display: which refresh each frame went
/// up at (see `FramePresenter`) — not when it was decoded or queued, which says little about what was seen.
struct ViewerStats {
    /// Frames of the remote screen changing that were shown. Passes that only sharpen a still picture
    /// are not counted.
    var fps: Double = 0
    /// Frames that arrived and were decoded, shown or not.
    var receivedFPS: Double = 0
    var bitrateMbps: Double = 0
    /// From capture on the host to the glass here.
    var latencyMs: Double = 0
    var latencyP95Ms: Double = 0
    var decodeMs: Double = 0
    var rttMs: Double = 0
    var lostPackets: UInt32 = 0
    var keyframeRequests: UInt32 = 0
    var width = 0
    var height = 0
    var chroma444 = false
    var audioBufferMs: Double = 0
    var audioPackets: UInt32 = 0
    /// Time between consecutive frames of a motion on the glass. Even spacing is what looks smooth.
    var frameIntervalP95Ms: Double = 0
    var frameIntervalMaxMs: Double = 0
    /// Frames of a motion that went up a refresh or more away from where the host's cadence put them:
    /// what the eye sees as a hitch. Per second.
    var hitches = 0
    /// Frames that were decoded but never shown (a newer one was due by then). Per second.
    var skipped = 0
    /// How long the typical frame of the last second waited for its refresh after being decoded.
    var playoutDelayMs: Double = 0
    /// How often this Mac's display is refreshing (Hz).
    var displayHz: Double = 0
    /// What the host says about its end (nil from a host that doesn't say).
    var host: HostReport?
}

enum ViewerTarget: Hashable {
    case bonjour(DiscoveredHost)
    case address(host: String, port: UInt16)

    var displayName: String {
        switch self {
        case let .bonjour(h): return h.name
        case let .address(host, _): return host
        }
    }
}

/// One connection from this Mac to a host: receives and shows its screen, plays its audio,
/// sends keyboard / pointer input, and (when wanted) this Mac's camera and microphone.
final class ViewerSession: ObservableObject, Identifiable {
    enum State: Equatable {
        case idle
        case connecting
        case connected
        case ended(String?)
    }

    let id = UUID()
    let target: ViewerTarget
    @Published private(set) var state = State.idle
    @Published private(set) var stats = ViewerStats()
    @Published private(set) var streamInfo: StreamInfo?
    @Published private(set) var hostName: String
    @Published private(set) var hostHasCamera = false
    @Published private(set) var hostHasMic = false
    @Published private(set) var cameraLive = false
    @Published private(set) var micLive = false
    @Published private(set) var hostWantsCamera = false
    @Published private(set) var hostWantsMic = false
    @Published var settings: ViewerSettings {
        didSet { settingsChanged(from: oldValue) }
    }

    /// Testing: make what arrives from the host late, lost or stalled, as a poor network would.
    var impairment: ImpairedLink.Impairment?
    /// Testing: send camera / microphone even if the host has no virtual device to put them on.
    var assumeHostDevices = false
    /// False in view-only mode: nothing typed or clicked here reaches the host.
    var sendsInput: Bool { !settings.viewOnly }

    /// The layer the remote screen is drawn into. The display view hosts it.
    var displayLayer: CALayer { presenter.layer }
    private let presenter = FramePresenter()
    /// Remote pointer changed (nil = hide the local pointer because the host draws it). Main queue.
    var onCursor: ((NSCursor?) -> Void)?

    let accessKey: String
    private let queue = DispatchQueue(label: "remotemac.viewer.net", qos: .userInteractive)
    private var control: ControlChannel?
    private var transport: MediaTransport?
    private var keys: SessionKeys?
    private var clientNonce = Data()
    private var greeted = false
    private var welcomed = false
    private var mediaBound = false
    private var finished = false
    private var helloTimer: DispatchSourceTimer?
    private var statsTimer: DispatchSourceTimer?

    private let decoder = VideoDecoder()
    private let audio = ClientAudio()
    private let camera = CameraCapturer()
    private var cameraEncoder: VideoEncoder?
    private let cameraLock = UnfairLock()
    private let clipboard = ClipboardSync()
    private var cursors: [UInt64: NSCursor] = [:]
    private var cursorInVideo = false

    // Session queue state.
    private var live: ViewerSettings // copy of `settings` owned by the session queue
    private var viewport = CGSize(width: 1920, height: 1080)
    private var displayFPS = 60 // what the screen showing the stream can refresh at
    private var viewportScale = 2 // pixels per point on that screen
    private var activity: NSObjectProtocol?
    private var lastSentRequest: VideoRequest?
    private var delay = DelayEstimator()

    // Stats (guarded by statsLock).
    private let statsLock = UnfairLock()
    private var frameCount = 0
    private var decodedCount = 0
    private var hitchCount = 0
    private var latency = RollingStat(capacity: 240)
    private var decodeTimes = RollingStat(capacity: 240)
    private var waits = RollingStat(capacity: 240)
    private var intervals = RollingStat(capacity: 240)
    private var lastGlass: Double = 0
    private var lastShownCapture: Double = 0
    private var refreshPeriod: Double = 0
    private var clockOffsetMicros: Int64 = 0
    private var hostReport: HostReport?
    private var lastSkipped = 0
    private var lastBytes: UInt64 = 0
    private var lastStatsTime = Clock.now()
    private var pendingWidth = 0
    private var pendingHeight = 0

    init(target: ViewerTarget, accessKey: String, settings: ViewerSettings) {
        self.target = target
        self.accessKey = accessKey
        self.settings = settings
        live = settings
        hostName = target.displayName
        presenter.setSmooth(settings.smoothPlayout)
        presenter.onPresented = { [weak self] shown in self?.framePresented(shown) }
        presenter.onLayerFailed = { [weak self] in self?.queue.async { self?.control?.send(.requestKeyframe) } }
    }

    // MARK: Connect

    /// `viewportPixels` is the size the stream will be shown at, `scale` how many of those pixels make a
    /// point and `displayFPS` how often that screen refreshes, so the host can match all three from the
    /// first frame.
    func connect(viewportPixels: CGSize, displayFPS: Int, scale: Int) {
        guard state == .idle else { return }
        state = .connecting
        presenter.setDisplayFPS(displayFPS)
        presenter.start()
        queue.async { [self] in
            viewport = viewportPixels
            self.displayFPS = displayFPS
            viewportScale = scale
            let endpoint: NWEndpoint
            switch target {
            case let .bonjour(host): endpoint = host.endpoint
            case let .address(host, port): endpoint = .hostPort(host: NWEndpoint.Host(host), port: NWEndpoint.Port(rawValue: port) ?? .any)
            }
            let channel = ControlChannel(connection: NWConnection(to: endpoint, using: ControlChannel.tcpParameters()), queue: queue)
            control = channel
            clientNonce = Handshake.randomNonce()
            channel.onReady = { [weak self] in
                guard let self else { return }
                channel.sendFrame(Handshake.greeting(nonce: self.clientNonce))
            }
            channel.onFrame = { [weak self] frame in self?.handleFrame(frame) }
            channel.onClosed = { [weak self] reason in
                guard let self else { return }
                switch reason {
                case .local:
                    self.finish(nil)
                case .authenticationFailed:
                    self.finish("The access key is wrong.")
                case .remoteClosed:
                    // The host drops the connection without a word when it can't authenticate us.
                    self.finish(self.welcomed ? "The host closed the connection." : "The host refused the connection. Check the access key.")
                case .protocolViolation:
                    self.finish("The host sent something unexpected.")
                case let .network(message):
                    self.finish(self.welcomed ? "Connection lost: \(message)" : "Couldn't reach the host: \(message)")
                }
            }
            channel.start()
            queue.asyncAfter(deadline: .now() + 10) { [weak self] in
                guard let self, !self.mediaBound, !self.finished else { return }
                self.fail(self.welcomed ? "Connected, but no video arrived. UDP port \(RemoteMacService.defaultPort) may be blocked by a firewall." : "Timed out connecting to the host.")
            }
        }
    }

    func disconnect() {
        queue.async { [self] in
            guard !finished else { return }
            control?.send(.bye(reason: "bye"))
            fail(nil)
        }
    }

    private func currentRequest() -> VideoRequest {
        // Automatic: every frame this screen can show. And never more than it can show, whatever was
        // chosen: the extra frames would only be thrown away here, unevenly.
        let shows = min(max(displayFPS, 30), 120)
        let fps = live.maxFPS == ViewerSettings.automaticFPS ? shows : min(live.maxFPS, shows)
        return VideoRequest(viewportWidth: UInt16(clamping: Int(viewport.width)), viewportHeight: UInt16(clamping: Int(viewport.height)),
                     maxFPS: UInt8(clamping: fps), maxBitrateKbps: UInt32(live.maxBitrateMbps * 1000),
                     prefer444: live.chroma444, clientSideCursor: true, maxLongEdge: live.quality.maxLongEdge,
                     viewportScale: UInt8(clamping: viewportScale), display: live.display)
    }

    private func handleFrame(_ frame: Data) {
        guard let control else { return }
        if !greeted {
            guard let hostNonce = try? Handshake.parseGreeting(frame) else {
                fail("That doesn't look like a RemoteMac host.")
                return
            }
            greeted = true
            let keys = SessionKeys.derive(accessKey: accessKey, clientNonce: clientNonce, hostNonce: hostNonce, role: .client)
            self.keys = keys
            control.installKeys(keys)
            let request = currentRequest()
            lastSentRequest = request
            control.send(.hello(Hello(clientName: Host.current().localizedName ?? "Mac", appVersion: AppInfo.version, video: request)))
            return
        }
        guard let message = try? ControlMessage(decoding: frame) else { return }
        switch message {
        case let .welcome(welcome):
            welcomed = true
            DispatchQueue.main.async { [self] in
                hostName = welcome.hostName
                hostHasCamera = welcome.hasVirtualCamera
                hostHasMic = welcome.hasVirtualMic
            }
            openMedia(welcome)
        case let .reject(reason):
            fail(reason)
        case let .bye(reason):
            fail(reason == "bye" ? nil : reason)
        case let .streamInfo(info):
            cursorInVideo = info.cursorInVideo
            DispatchQueue.main.async { [self] in
                streamInfo = info
                if info.cursorInVideo { onCursor?(nil) }
            }
        case let .cursorShape(shape):
            handleCursor(shape)
        case let .deviceDemand(cameraWanted, micWanted):
            DispatchQueue.main.async { [self] in
                hostWantsCamera = cameraWanted
                hostWantsMic = micWanted
                applyUplink()
            }
        case let .hostReport(report):
            statsLock.withLock { hostReport = report }
        case .requestKeyframe:
            cameraLock.withLock { cameraEncoder }?.requestKeyframe()
        case let .clipboard(text):
            DispatchQueue.main.async { [self] in
                if settings.syncClipboard { clipboard.apply(text) }
            }
        default:
            break
        }
    }

    private func openMedia(_ welcome: Welcome) {
        guard let keys, let control else { return }
        // Same address the control connection resolved to, on the host's media port.
        guard case let .hostPort(host, _)? = control.remoteEndpoint, let port = NWEndpoint.Port(rawValue: welcome.udpPort) else {
            fail("Couldn't work out the host's address.")
            return
        }
        let link = UDPLink(connection: NWConnection(host: host, port: port, using: UDPLink.parameters()), queue: queue)
        link.onFailed = { [weak self] message in self?.fail("Media connection failed: \(message)") }
        let transport = MediaTransport(link: impairment.map { ImpairedLink(link, queue: queue, impairment: $0) } ?? link, keys: keys, queue: queue)
        self.transport = transport
        transport.onSessionPacket = { [weak self] kind, _ in
            if kind == 7 { self?.mediaReady() }
        }
        transport.onVideoFrame = { [weak self] frame in self?.handleVideo(frame) }
        transport.onNeedKeyframe = { [weak self] in self?.control?.send(.requestKeyframe) }
        transport.onAudio = { [weak self] seq, _, payload in
            guard let self, self.live.playAudio else { return }
            self.audio.playback.push(seq: seq, int16: payload)
        }
        link.start()
        transport.start()

        // Knock until the host answers on this flow.
        let token = welcome.sessionToken
        let timer = DispatchSource.makeTimerSource(queue: queue)
        timer.schedule(deadline: .now(), repeating: .milliseconds(80))
        timer.setEventHandler { [weak self, weak transport] in
            guard let self, !self.mediaBound else { return }
            transport?.sendSessionPacket(kind: 6, payload: token)
        }
        timer.resume()
        helloTimer = timer
    }

    private func mediaReady() {
        guard !mediaBound else { return }
        mediaBound = true
        helloTimer?.cancel()
        helloTimer = nil

        decoder.onDecoded = { [weak self] frame in
            guard let self else { return }
            self.statsLock.withLock {
                if !frame.still { self.decodedCount += 1 }
                self.decodeTimes.add(frame.decodeMillis)
            }
            self.presenter.enqueue(frame)
        }
        decoder.onFailure = { [weak self] in
            self?.transport?.resyncIncomingVideo()
            self?.control?.send(.requestKeyframe)
        }
        audio.onMicPacket = { [weak self] data, timestamp in self?.transport?.sendAudio(data, timestamp: timestamp) }
        audio.onMicStateChanged = { [weak self] on in
            self?.micLive = on
            self?.reportUplink()
        }
        audio.start()

        let timer = DispatchSource.makeTimerSource(queue: queue)
        timer.schedule(deadline: .now() + .milliseconds(250), repeating: .milliseconds(250), leeway: .milliseconds(30))
        timer.setEventHandler { [weak self] in self?.statsTick() }
        timer.resume()
        statsTimer = timer

        DispatchQueue.main.async { [self] in
            state = .connected
            // Timers and queues here pace what reaches the screen: no App Nap, no timer coalescing.
            activity = ProcessInfo.processInfo.beginActivity(options: [.userInitiated, .latencyCritical], reason: "RemoteMac viewing \(hostName)")
            if settings.syncClipboard {
                clipboard.start { [weak self] text in self?.control?.send(.clipboard(text)) }
            }
            applyUplink()
        }
    }

    // MARK: Video

    private func handleVideo(_ frame: FrameAssembler.Frame) {
        if let capture = VideoFrameInfo.captureTimeMicros(of: frame.data), let transport {
            let hostNow = Int64(Clock.nowMicros()) + transport.remoteClockOffsetMicros
            delay.add(transitMs: Double(hostNow - Int64(capture)) / 1000, now: Clock.now())
        }
        decoder.decode(frame.data)
    }

    /// A frame has been handed to the screen, for the refresh it says. Called on the presenting thread, in order.
    private func framePresented(_ shown: FramePresenter.Presented) {
        statsLock.withLock {
            pendingWidth = shown.width
            pendingHeight = shown.height
            refreshPeriod = shown.refreshPeriod
            waits.add(shown.waited * 1000)
            let latencyMs = (shown.glass - shown.capture) * 1000 + Double(clockOffsetMicros) / 1000
            if latencyMs > -50, latencyMs < 5000 { latency.add(max(0, latencyMs)) }
            // Cadence is about motion: a still picture being sharpened has none, and neither has the first
            // frame after a pause.
            guard !shown.still else {
                lastGlass = 0
                return
            }
            frameCount += 1
            let captured = shown.capture - lastShownCapture
            if lastGlass > 0, captured > 0, captured <= 0.05 {
                let spacing = shown.glass - lastGlass
                intervals.add(spacing * 1000)
                // On screen as far apart as they were captured, to within half a refresh: even. (A frame
                // that was skipped leaves the ones around it evenly placed: it is counted as skipped.)
                if abs(spacing - captured) > shown.refreshPeriod * 0.5 { hitchCount += 1 }
            }
            lastGlass = shown.glass
            lastShownCapture = shown.capture
        }
    }

    /// The screen the picture is on refreshed at `timestamp` and will next at `target` (the view's
    /// display link says so, on every refresh): frames are handed over in step with it.
    func displayRefreshed(timestamp: Double, target: Double) {
        presenter.refresh(timestamp: timestamp, target: target)
    }

    // MARK: Input / viewport

    func send(_ event: InputEvent, force: Bool = false) {
        guard state == .connected, sendsInput || force else { return }
        control?.send(.input(event))
    }

    /// The view tells us how many pixels it has, how many make a point and how fast its screen
    /// refreshes; the host is asked to match (debounced by the view).
    func updateViewport(pixels: CGSize, displayFPS: Int, scale: Int) {
        presenter.setDisplayFPS(displayFPS)
        queue.async { [self] in
            guard pixels.width >= 64, pixels.height >= 64 else { return }
            viewport = pixels
            self.displayFPS = displayFPS
            viewportScale = scale
            sendRequestIfChanged()
        }
    }

    private func sendRequestIfChanged() {
        guard welcomed else { return }
        let request = currentRequest()
        guard request != lastSentRequest else { return }
        lastSentRequest = request
        control?.send(.videoRequest(request))
    }

    private func settingsChanged(from old: ViewerSettings) {
        let snapshot = settings
        queue.async { [self] in
            live = snapshot
            sendRequestIfChanged()
        }
        if old.smoothPlayout != settings.smoothPlayout { presenter.setSmooth(snapshot.smoothPlayout) }
        if !settings.playAudio { audio.playback.reset() }
        if old.syncClipboard != settings.syncClipboard, state == .connected {
            if settings.syncClipboard {
                clipboard.start { [weak self] text in self?.control?.send(.clipboard(text)) }
            } else {
                clipboard.stop()
            }
        }
        applyUplink()
    }

    private func handleCursor(_ shape: CursorShape) {
        DispatchQueue.main.async { [self] in
            if !shape.png.isEmpty, let rep = NSBitmapImageRep(data: shape.png) {
                let image = NSImage(size: NSSize(width: CGFloat(shape.width), height: CGFloat(shape.height)))
                rep.size = image.size
                image.addRepresentation(rep)
                cursors[shape.id] = NSCursor(image: image, hotSpot: NSPoint(x: CGFloat(shape.hotX), y: CGFloat(shape.hotY)))
                if cursors.count > 200 { cursors.removeAll() }
            }
            guard !cursorInVideo, let cursor = cursors[shape.id] else { return }
            onCursor?(cursor)
        }
    }

    // MARK: Camera / microphone uplink (main queue)

    private func wants(_ mode: DeviceMode, hostDemand: Bool, available: Bool) -> Bool {
        guard available, state == .connected else { return false }
        switch mode {
        case .auto: return hostDemand
        case .on: return true
        case .off: return false
        }
    }

    private func applyUplink() {
        let wantCamera = wants(settings.cameraMode, hostDemand: hostWantsCamera, available: hostHasCamera || assumeHostDevices)
        let wantMic = wants(settings.micMode, hostDemand: hostWantsMic, available: hostHasMic || assumeHostDevices)

        if wantCamera, !camera.running, !cameraStarting {
            cameraStarting = true
            requestAccess(.video) { [weak self] granted in
                guard let self else { return }
                guard granted else {
                    self.cameraStarting = false
                    return
                }
                self.camera.onFrame = { [weak self] buffer, micros in self?.encodeCamera(buffer, micros: micros) }
                self.camera.start(deviceID: self.settings.cameraDeviceID) { ok in
                    DispatchQueue.main.async {
                        self.cameraStarting = false
                        self.cameraLive = ok
                        self.reportUplink()
                        // The demand may have gone away while the camera was spinning up.
                        self.applyUplink()
                    }
                }
            }
        } else if !wantCamera, camera.running || cameraLive {
            camera.stop()
            cameraLive = false
            cameraLock.withLock {
                cameraEncoder?.invalidate()
                cameraEncoder = nil
            }
            reportUplink()
        }

        if wantMic {
            requestAccess(.audio) { [weak self] granted in
                guard let self, granted else { return }
                self.audio.setMicrophone(enabled: true, echoCancellation: self.settings.echoCancellation)
            }
        } else {
            audio.setMicrophone(enabled: false, echoCancellation: settings.echoCancellation)
        }
    }

    private var cameraStarting = false

    private func requestAccess(_ type: AVMediaType, _ completion: @escaping (Bool) -> Void) {
        switch AVCaptureDevice.authorizationStatus(for: type) {
        case .authorized:
            completion(true)
        case .notDetermined:
            AVCaptureDevice.requestAccess(for: type) { granted in DispatchQueue.main.async { completion(granted) } }
        default:
            completion(false)
        }
    }

    private func reportUplink() {
        control?.send(.uplinkState(camera: cameraLive, microphone: micLive))
    }

    /// Camera queue.
    private func encodeCamera(_ buffer: CVPixelBuffer, micros: UInt64) {
        guard let transport else { return }
        let w = CVPixelBufferGetWidth(buffer), h = CVPixelBufferGetHeight(buffer)
        var encoder = cameraLock.withLock { cameraEncoder }
        if encoder == nil || encoder!.settings.width != w || encoder!.settings.height != h {
            encoder?.invalidate()
            let bitrate = w >= 1920 ? 8_000_000 : 4_000_000
            guard let fresh = try? VideoEncoder(settings: EncoderSettings(width: w, height: h, fps: 30, bitrate: bitrate, codec: .hevc)) else { return }
            fresh.onEncoded = { [weak transport] frame in transport?.sendVideoFrame(frame.payload, keyframe: frame.keyframe) }
            cameraLock.withLock { cameraEncoder = fresh }
            encoder = fresh
        }
        encoder?.encode(buffer, captureTimeMicros: micros)
    }

    // MARK: Stats / liveness (session queue)

    private func statsTick() {
        guard let transport, !finished else { return }
        if transport.silence > 6 {
            fail("The host stopped responding.")
            return
        }
        let t = transport.stats
        let clockOffset = transport.remoteClockOffsetMicros
        statsLock.withLock { clockOffsetMicros = clockOffset }
        control?.send(.receiverReport(ReceiverReport(framesDelivered: t.receive.framesDelivered, packetsReceived: t.receive.packetsReceived,
                                                     packetsLost: t.receive.packetsNacked, keyframeRequests: t.receive.keyframeRequests,
                                                     excessDelayMs: Float(delay.excessMs), rttMs: Float(transport.rtt * 1000))))
        let now = Clock.now()
        let dt = now - lastStatsTime
        guard dt >= 1 else { return }
        var s = ViewerStats()
        let skippedSoFar = presenter.pacing.skipped
        statsLock.withLock {
            s.fps = Double(frameCount) / dt
            s.receivedFPS = Double(decodedCount) / dt
            s.latencyMs = latency.percentile(0.5)
            s.latencyP95Ms = latency.percentile(0.95)
            s.decodeMs = decodeTimes.percentile(0.5)
            s.width = pendingWidth
            s.height = pendingHeight
            // What waiting for the right refresh cost the frames of this second.
            s.playoutDelayMs = waits.percentile(0.5)
            waits.reset()
            s.frameIntervalP95Ms = intervals.percentile(0.95)
            s.frameIntervalMaxMs = intervals.max
            s.hitches = Int((Double(hitchCount) / dt).rounded())
            s.skipped = Int((Double(skippedSoFar - lastSkipped) / dt).rounded())
            s.displayHz = refreshPeriod > 0 ? 1 / refreshPeriod : 0
            s.host = hostReport
            lastSkipped = skippedSoFar
            // Per-second figures: a hitch shows up in the second it happened and nowhere else.
            intervals.reset()
            latency.reset()
            decodeTimes.reset()
            frameCount = 0
            decodedCount = 0
            hitchCount = 0
        }
        s.bitrateMbps = Double(t.bytesReceived &- lastBytes) * 8 / dt / 1e6
        s.rttMs = transport.rtt * 1000
        s.lostPackets = t.receive.packetsNacked
        s.keyframeRequests = t.receive.keyframeRequests
        s.audioBufferMs = audio.playback.stats.bufferedMs
        s.audioPackets = t.audioPacketsReceived
        lastBytes = t.bytesReceived
        lastStatsTime = now
        DispatchQueue.main.async { [self] in
            s.chroma444 = streamInfo?.chroma444 ?? false
            stats = s
        }
    }

    // MARK: Teardown

    private func fail(_ message: String?) {
        guard !finished else { return }
        control?.close(.local)
        finish(message)
    }

    private func finish(_ message: String?) {
        guard !finished else { return }
        finished = true
        helloTimer?.cancel()
        helloTimer = nil
        statsTimer?.cancel()
        statsTimer = nil
        transport?.close()
        transport = nil
        audio.stop()
        camera.stop()
        cameraLock.withLock {
            cameraEncoder?.invalidate()
            cameraEncoder = nil
        }
        decoder.onDecoded = nil
        DispatchQueue.main.async { [self] in
            presenter.stop()
            if let activity { ProcessInfo.processInfo.endActivity(activity) }
            activity = nil
            clipboard.stop()
            cameraLive = false
            micLive = false
            state = .ended(message)
        }
    }
}
