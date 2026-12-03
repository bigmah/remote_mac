import AppKit
import CoreMedia
import CoreVideo
import Foundation
import Network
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
    var fps: Double = 0
    var bitrateMbps: Double = 0
    var targetMbps: Double = 0
    var encodeMs: Double = 0
    var width = 0
    var height = 0
    var rttMs: Double = 0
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

    private var transport: MediaTransport?
    private let capturer = ScreenCapturer()
    private let captureQueue = DispatchQueue(label: "remotemac.host.encode", qos: .userInteractive)
    private let injector = InputInjector()
    private let cursorMonitor = CursorMonitor()
    private let muter = SpeakerMuter()
    private let clipboard = ClipboardSync()
    private var activity: NSObjectProtocol?

    // Video — touched on captureQueue unless noted.
    private let stateLock = UnfairLock()
    private var encoder: VideoEncoder? // guarded by stateLock for cross-queue use
    private var lastFrame: CVPixelBuffer?
    private var lastSubmit: Double = 0
    private var refreshesLeft = 0
    private var inFlight = 0 // guarded by stateLock
    private var wantKeyframeNow = false // guarded by stateLock
    private var refreshTimer: DispatchSourceTimer?
    private var clientCursor = false
    private var streamInfoSent: StreamInfo?

    // Rate control — session queue.
    private var bitrate = BitrateController(start: 20_000_000, minimum: 2_000_000, maximum: 40_000_000)
    private var lastReport: ReceiverReport?

    // Audio.
    private let audioPacketizer = PCMPacketizer(channels: 2)
    private let micJitter = AudioJitterBuffer(channels: 1, targetMs: 25)
    private lazy var micOutput = AudioDeviceOutput(source: micJitter)

    // Camera uplink.
    private let cameraQueue = DispatchQueue(label: "remotemac.host.camera", qos: .userInitiated)
    private var cameraDecoder: VideoDecoder?
    private let cameraFeeder = VirtualCameraFeeder()
    private var uplinkCamera = false
    private var uplinkMic = false

    // Stats.
    private var statFrames = 0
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
            request = r
            bitrate.setMaximum(Int(r.maxBitrateKbps) * 1000)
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
        return ScreenCapturer.Config(maxWidth: maxW, maxHeight: maxH, fps: Int(min(max(request.maxFPS, 15), 120)), showCursor: !clientCursor,
                                     pixelFormat: request.prefer444 ? kCVPixelFormatType_32BGRA : kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange)
    }

    private func beginStreaming() {
        activity = ProcessInfo.processInfo.beginActivity(options: [.userInitiated, .idleDisplaySleepDisabled, .latencyCritical],
                                                         reason: "RemoteMac session with \(clientName)")
        bitrate = BitrateController(start: 20_000_000, minimum: 2_000_000, maximum: max(2_000_000, Int(request.maxBitrateKbps) * 1000))
        injector.wakeDisplay() // a sleeping display captures as black
        if config.muteSpeakers { muter.mute() }

        capturer.onFrame = { [weak self] buffer, micros in
            // Hop to our own queue so capture, idle refresh and encoder rebuilds are serialised.
            self?.captureQueue.async { self?.submit(buffer, captureMicros: micros, isRefresh: false) }
        }
        audioPacketizer.onPacket = { [weak self] data, timestamp in self?.transport?.sendAudio(data, timestamp: timestamp) }
        capturer.onAudio = { [weak self] sample in self?.handleSystemAudio(sample) }
        capturer.onStopped = { [weak self] error in
            self?.queue.async { self?.close(reason: "Screen capture stopped: \(error?.localizedDescription ?? "unknown")") }
        }

        let config = captureConfig()
        Task { [weak self] in
            guard let self else { return }
            do {
                let geometry = try await self.capturer.start(config: config)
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

        // Idle refresh: once the screen stops changing, re-encode the last frame a couple of
        // times so text sharpens up to full quality instead of staying at "motion" quality.
        let refresh = DispatchSource.makeTimerSource(queue: captureQueue)
        refresh.schedule(deadline: .now() + .milliseconds(100), repeating: .milliseconds(40), leeway: .milliseconds(5))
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
        let cursorWasClient = streamInfoSent?.cursorInVideo == false
        Task { [weak self] in
            guard let self else { return }
            if let geometry = try? await self.capturer.update(config: config) {
                self.queue.async { self.injector.setDisplayBounds(geometry.bounds) }
            }
            // Chroma / cursor mode may have changed even if the size didn't: force a new encoder.
            self.captureQueue.async {
                if cursorWasClient != self.clientCursor || self.encoder?.settings.chroma444 != self.request.prefer444 {
                    self.stateLock.withLock { self.encoder?.invalidate(); self.encoder = nil }
                    if let frame = self.lastFrame { self.submit(frame, captureMicros: Clock.nowMicros(), isRefresh: true) }
                }
            }
        }
    }

    /// Runs on captureQueue.
    private func submit(_ buffer: CVPixelBuffer, captureMicros: UInt64, isRefresh: Bool) {
        guard phase == .streaming, let transport else { return }
        let width = CVPixelBufferGetWidth(buffer), height = CVPixelBufferGetHeight(buffer)
        if !isRefresh {
            lastFrame = buffer
            refreshesLeft = 2
        }

        var current: VideoEncoder? = stateLock.withLock { encoder }
        if current == nil || current!.settings.width != width || current!.settings.height != height {
            current?.invalidate()
            let fps = Int(min(max(request.maxFPS, 15), 120))
            let settings = EncoderSettings(width: width, height: height, fps: fps, bitrate: bitrate.current, codec: .hevc, chroma444: request.prefer444)
            guard let fresh = try? VideoEncoder(settings: settings) else {
                Log.error("could not create encoder for \(width)x\(height)")
                return
            }
            fresh.onEncoded = { [weak self, weak transport] frame in
                guard let self else { return }
                transport?.sendVideoFrame(frame.payload, keyframe: frame.keyframe)
                self.stateLock.withLock {
                    self.inFlight = max(0, self.inFlight - 1)
                    self.statFrames += 1
                    self.statBytes += frame.payload.count
                    self.statEncode.add(frame.encodeMillis)
                }
            }
            stateLock.withLock {
                encoder = fresh
                inFlight = 0
            }
            current = fresh
            let display = capturer.geometry?.bounds.size ?? CGSize(width: width, height: height)
            let info = StreamInfo(width: UInt16(clamping: width), height: UInt16(clamping: height),
                                  displayPointsWidth: UInt16(clamping: Int(display.width)), displayPointsHeight: UInt16(clamping: Int(display.height)),
                                  fps: UInt8(clamping: fps), codec: .hevc, chroma444: fresh.chroma444, cursorInVideo: !clientCursor)
            streamInfoSent = info
            control.send(.streamInfo(info))
            Log.info("encoder \(width)x\(height) 4:4:4=\(fresh.chroma444) bitrate=\(bitrate.current / 1000) kbps")
        }
        guard let encoder = current else { return }

        // If the encoder is behind, skip this frame rather than queueing latency. The idle
        // refresh picks the newest frame up as soon as there is room.
        let busy = stateLock.withLock { () -> Bool in
            if inFlight >= 2 { return true }
            inFlight += 1
            return false
        }
        if busy {
            refreshesLeft = max(refreshesLeft, 1)
            return
        }
        lastSubmit = Clock.now()
        if !encoder.encode(buffer, captureTimeMicros: captureMicros) {
            stateLock.withLock { inFlight = max(0, inFlight - 1) }
        }
    }

    /// Runs on captureQueue.
    private func idleTick() {
        guard phase == .streaming, let frame = lastFrame else { return }
        let keyNow = stateLock.withLock { () -> Bool in
            let k = wantKeyframeNow
            wantKeyframeNow = false
            return k
        }
        let idleFor = Clock.now() - lastSubmit
        if keyNow, idleFor > 0.03 {
            // A keyframe was requested while the screen is static: nothing else would carry it.
            submit(frame, captureMicros: Clock.nowMicros(), isRefresh: true)
        } else if refreshesLeft > 0, idleFor > 0.12 {
            refreshesLeft -= 1
            submit(frame, captureMicros: Clock.nowMicros(), isRefresh: true)
        }
    }

    private func forceKeyframe() {
        stateLock.withLock {
            encoder?.requestKeyframe()
            wantKeyframeNow = true
        }
    }

    private func handleSystemAudio(_ sample: CMSampleBuffer) {
        guard phase == .streaming else { return }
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
        if let newRate = bitrate.update(lossFraction: loss, excessDelayMs: Double(r.excessDelayMs), now: Clock.now()) {
            stateLock.withLock { encoder }?.setBitrate(newRate)
        }
        stateLock.withLock { _stats.rttMs = Double(r.rttMs) }
    }

    private func statusTick() {
        guard phase == .streaming else { return }
        if let transport, transport.silence > 6 {
            close(reason: "Viewer stopped responding")
            return
        }
        let now = Clock.now()
        stateLock.withLock {
            let dt = now - statWindowStart
            if dt >= 1 {
                _stats.fps = Double(statFrames) / dt
                _stats.bitrateMbps = Double(statBytes) * 8 / dt / 1e6
                _stats.encodeMs = statEncode.percentile(0.5)
                _stats.targetMbps = Double(bitrate.current) / 1e6
                _stats.width = encoder?.settings.width ?? 0
                _stats.height = encoder?.settings.height ?? 0
                statFrames = 0
                statBytes = 0
                statWindowStart = now
            }
        }
        // Tell the viewer when an app here opens (or closes) the virtual camera / microphone,
        // so it can switch its real devices on only while they are wanted.
        let demand = (camera: VirtualCameraFeeder.isInUse, mic: VirtualMic.isInUse)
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
            Task { await capturer.stop() }
            captureQueue.async { [self] in
                stateLock.withLock {
                    encoder?.invalidate()
                    encoder = nil
                }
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
