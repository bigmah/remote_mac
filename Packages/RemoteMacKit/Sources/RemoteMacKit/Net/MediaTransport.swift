import Foundation
import Network

/// Something that can carry unreliable datagrams. Real sessions use `UDPLink`; tests use an
/// in-memory lossy link.
public protocol DatagramLink: AnyObject {
    func send(_ datagrams: [Data])
    /// Set once before traffic starts. Invoked on the transport's queue.
    var onReceive: ((Data) -> Void)? { get set }
    func close()
}

/// `DatagramLink` over a connected Network.framework UDP flow.
public final class UDPLink: DatagramLink {
    private let connection: NWConnection
    private let queue: DispatchQueue
    private var closed = false
    public var onReceive: ((Data) -> Void)?
    public var onFailed: ((String) -> Void)?

    public static func parameters() -> NWParameters {
        let p = NWParameters.udp
        // Maps to the Wi-Fi "video" access category so the stream is prioritised over bulk traffic.
        p.serviceClass = .interactiveVideo
        p.includePeerToPeer = false
        p.allowLocalEndpointReuse = true
        return p
    }

    /// Takes a connection that may or may not have been started yet.
    public init(connection: NWConnection, queue: DispatchQueue) {
        self.connection = connection
        self.queue = queue
    }

    public func start() {
        connection.stateUpdateHandler = { [weak self] state in
            if case let .failed(error) = state { self?.onFailed?(error.localizedDescription) }
        }
        if connection.state == .setup { connection.start(queue: queue) }
        receiveLoop()
    }

    public func send(_ datagrams: [Data]) {
        guard !closed else { return }
        if datagrams.count == 1 {
            connection.send(content: datagrams[0], completion: .idempotent)
            return
        }
        connection.batch {
            for d in datagrams { connection.send(content: d, completion: .idempotent) }
        }
    }

    public func close() {
        closed = true
        connection.stateUpdateHandler = nil
        connection.cancel()
    }

    private func receiveLoop() {
        connection.receiveMessage { [weak self] data, _, _, error in
            guard let self, !self.closed else { return }
            if let data, !data.isEmpty { self.onReceive?(data) }
            if error != nil { return }
            self.receiveLoop()
        }
    }
}

/// The real-time media flow between host and viewer: encrypted datagrams carrying video
/// frames (with NACK-based repair), audio packets and clock-sync pings.
///
/// Symmetric: each side can send one video stream and one audio stream and receive one of
/// each. The host sends screen + system audio and receives camera + microphone.
///
/// Internally everything runs on `queue`; public send methods hop onto it.
public final class MediaTransport {
    public struct Stats {
        public var bytesSent: UInt64 = 0
        public var bytesReceived: UInt64 = 0
        public var videoFramesSent: UInt32 = 0
        public var retransmittedPackets: UInt32 = 0
        public var audioPacketsReceived: UInt32 = 0
        public var undecryptable: UInt32 = 0
        public var receive = FrameAssembler.Stats()
    }

    private let link: DatagramLink
    private let sealer: Sealer
    private let opener: Opener
    private let queue: DispatchQueue
    private let assembler = FrameAssembler()
    private var cache = RetransmitCache()
    private var timer: DispatchSourceTimer?
    private var pacerTimer: DispatchSourceTimer?
    private var pacerRunning = false
    private var pending: [(frameID: UInt32, datagrams: ArraySlice<Data>)] = []
    private var nextFrameID: UInt32 = 0
    private var latestSentFrame: UInt32?
    private var audioSeq: UInt32 = 0
    private var tick: UInt64 = 0
    private var pingID: UInt32 = 0
    private var rttSamples: [(rtt: Double, offset: Int64)] = []
    private var statsLock = UnfairLock()
    private var _stats = Stats()
    private var _rtt: Double = 0
    private var _clockOffset: Int64 = 0
    private var _lastReceive: Double = 0
    private var started = false
    private var closed = false

    /// A complete, in-order video frame. Called on the transport queue.
    public var onVideoFrame: ((FrameAssembler.Frame) -> Void)?
    /// (sequence, timestamp in sample frames, PCM payload). Called on the transport queue.
    public var onAudio: ((UInt32, UInt32, Data) -> Void)?
    /// The incoming video stream can't be repaired; ask the peer for a keyframe.
    public var onNeedKeyframe: (() -> Void)?
    /// Raw datagram kinds this transport doesn't own (hello / helloAck) for session binding.
    public var onSessionPacket: ((UInt8, Data) -> Void)?

    /// Packets per 1 ms pacing slot when a frame is too big to send in one burst (64 ≈ 600 Mbit/s).
    public var burstPackets = 64
    public var maxPayload = VideoPacketizer.defaultMaxPayload

    public init(link: DatagramLink, keys: SessionKeys, queue: DispatchQueue) {
        self.link = link
        self.queue = queue
        sealer = Sealer(key: keys.send, channel: 1)
        opener = Opener(key: keys.receive, channel: 1, enforceOrder: false)
    }

    // MARK: Lifecycle

    public func start() {
        queue.async { [self] in
            guard !started, !closed else { return }
            started = true
            _lastReceive = Clock.now()
            link.onReceive = { [weak self] datagram in self?.receive(datagram) }
            let t = DispatchSource.makeTimerSource(flags: .strict, queue: queue)
            t.schedule(deadline: .now() + .milliseconds(4), repeating: .milliseconds(4), leeway: .milliseconds(1))
            t.setEventHandler { [weak self] in self?.onTick() }
            t.resume()
            timer = t
        }
    }

    public func close() {
        queue.async { [self] in
            guard !closed else { return }
            closed = true
            timer?.cancel()
            timer = nil
            if let p = pacerTimer {
                if !pacerRunning { p.resume() }
                p.cancel()
            }
            pacerTimer = nil
            pending.removeAll()
            link.onReceive = nil
            link.close()
        }
    }

    // MARK: Observability (thread-safe)

    public var stats: Stats { statsLock.withLock { _stats } }
    /// Smoothed round-trip time in seconds (0 until the first pong).
    public var rtt: Double { statsLock.withLock { _rtt } }
    /// Add to a local `Clock.nowMicros()` to get the peer's clock.
    public var remoteClockOffsetMicros: Int64 { statsLock.withLock { _clockOffset } }
    /// Seconds since anything valid arrived from the peer.
    public var silence: Double { Clock.now() - statsLock.withLock { _lastReceive } }

    // MARK: Sending

    /// Send one encoded frame. Safe to call from any thread; frames are numbered in call order.
    public func sendVideoFrame(_ frame: Data, keyframe: Bool) {
        queue.async { [self] in
            guard started, !closed else { return }
            let id = nextFrameID
            nextFrameID &+= 1
            let sealed = VideoPacketizer.packetize(frame: frame, frameID: id, keyframe: keyframe, maxPayload: maxPayload).map { sealer.seal($0) }
            cache.store(frameID: id, packets: sealed, now: Clock.now())
            statsLock.withLock { _stats.videoFramesSent &+= 1 }
            if pending.isEmpty, sealed.count <= burstPackets {
                transmit(sealed)
                latestSentFrame = id
            } else {
                // Spread big frames over a few milliseconds so they don't overrun Wi-Fi queues.
                pending.append((id, sealed[...]))
                startPacer()
            }
        }
    }

    /// Send one audio packet (already encoded PCM). `timestamp` is the sample-frame index of its first frame.
    public func sendAudio(_ payload: Data, timestamp: UInt32) {
        queue.async { [self] in
            guard started, !closed else { return }
            var d = Data(capacity: payload.count + 10)
            d.append(PacketKind.audio.rawValue)
            d.append(0)
            appendU32(&d, audioSeq)
            appendU32(&d, timestamp)
            d.append(payload)
            audioSeq &+= 1
            transmit([sealer.seal(d)])
        }
    }

    /// Send a small session datagram (hello / helloAck) through the same encrypted flow.
    public func sendSessionPacket(kind: UInt8, payload: Data) {
        queue.async { [self] in
            guard !closed else { return }
            var d = Data(capacity: payload.count + 1)
            d.append(kind)
            d.append(payload)
            transmit([sealer.seal(d)])
        }
    }

    private func transmit(_ datagrams: [Data]) {
        guard !datagrams.isEmpty else { return }
        var bytes = 0
        for d in datagrams { bytes += d.count }
        statsLock.withLock { _stats.bytesSent &+= UInt64(bytes) }
        link.send(datagrams)
    }

    private func startPacer() {
        if pacerTimer == nil {
            let t = DispatchSource.makeTimerSource(flags: .strict, queue: queue)
            t.schedule(deadline: .now(), repeating: .microseconds(1000), leeway: .microseconds(200))
            t.setEventHandler { [weak self] in self?.pace() }
            pacerTimer = t
        }
        if !pacerRunning {
            pacerRunning = true
            pacerTimer?.schedule(deadline: .now(), repeating: .microseconds(1000), leeway: .microseconds(200))
            pacerTimer?.resume()
        }
    }

    private func pace() {
        var budget = burstPackets
        // If the backlog is growing, drain faster rather than adding latency: aim to clear it in ~6 slots.
        let backlog = pending.reduce(0) { $0 + $1.datagrams.count }
        budget = max(budget, backlog / 6)
        while budget > 0, !pending.isEmpty {
            let take = min(budget, pending[0].datagrams.count)
            transmit(Array(pending[0].datagrams.prefix(take)))
            pending[0].datagrams = pending[0].datagrams.dropFirst(take)
            budget -= take
            if pending[0].datagrams.isEmpty {
                latestSentFrame = pending[0].frameID
                pending.removeFirst()
            }
        }
        if pending.isEmpty, pacerRunning {
            pacerRunning = false
            pacerTimer?.suspend()
        }
    }

    // MARK: Receiving

    private func receive(_ datagram: Data) {
        guard !closed else { return }
        guard let plain = try? opener.open(datagram), let kindByte = plain.first else {
            statsLock.withLock { _stats.undecryptable &+= 1 }
            return
        }
        let now = Clock.now()
        statsLock.withLock {
            _stats.bytesReceived &+= UInt64(datagram.count)
            _lastReceive = now
        }
        guard let kind = PacketKind(rawValue: kindByte) else { return }
        switch kind {
        case .video:
            assembler.ingest(plain, now: now)
            drainAssembler(now: now)
        case .audio:
            guard plain.count >= 10 else { return }
            var r = ByteReader(plain)
            _ = try? r.u16()
            guard let seq = try? r.u32(), let ts = try? r.u32() else { return }
            statsLock.withLock { _stats.audioPacketsReceived &+= 1 }
            onAudio?(seq, ts, r.rest())
        case .nack:
            handleNack(plain)
        case .ping:
            handlePing(plain)
        case .pong:
            handlePong(plain, now: now)
        case .hello, .helloAck:
            onSessionPacket?(kindByte, plain.subdata(in: (plain.startIndex + 1)..<plain.endIndex))
        }
    }

    private func drainAssembler(now: Double) {
        let out = assembler.process(now: now)
        if !out.nacks.isEmpty { sendNacks(out.nacks) }
        if out.needKeyframe { onNeedKeyframe?() }
        for frame in out.frames { onVideoFrame?(frame) }
        if !out.frames.isEmpty || !out.nacks.isEmpty || out.needKeyframe {
            let s = assembler.stats
            statsLock.withLock { _stats.receive = s }
        }
    }

    /// Ask the assembler to drop its state and wait for a keyframe (the decoder lost sync).
    public func resyncIncomingVideo() {
        queue.async { [self] in assembler.resync() }
    }

    private func sendNacks(_ entries: [NackEntry]) {
        var datagrams: [Data] = []
        var current = Data([PacketKind.nack.rawValue, 0])
        var count: UInt8 = 0
        func flush() {
            guard count > 0 else { return }
            current[current.startIndex + 1] = count
            datagrams.append(sealer.seal(current))
            current = Data([PacketKind.nack.rawValue, 0])
            count = 0
        }
        for e in entries {
            let size = 5 + e.indices.count * 2
            if current.count + size > maxPayload || count == 255 { flush() }
            appendU32(&current, e.frameID)
            current.append(UInt8(e.indices.count))
            for i in e.indices {
                current.append(UInt8(truncatingIfNeeded: i >> 8))
                current.append(UInt8(truncatingIfNeeded: i))
            }
            count += 1
        }
        flush()
        transmit(datagrams)
    }

    private func handleNack(_ plain: Data) {
        var r = ByteReader(plain)
        guard (try? r.u8()) != nil, let n = try? r.u8() else { return }
        var resend: [Data] = []
        for _ in 0..<n {
            guard let frameID = try? r.u32(), let c = try? r.u8() else { break }
            var indices: [UInt16] = []
            for _ in 0..<c {
                guard let i = try? r.u16() else { break }
                indices.append(i)
            }
            resend.append(contentsOf: cache.packets(for: NackEntry(frameID: frameID, indices: indices)))
        }
        guard !resend.isEmpty else { return }
        statsLock.withLock { _stats.retransmittedPackets &+= UInt32(resend.count) }
        // Repairs go out immediately, ahead of anything being paced.
        var i = 0
        while i < resend.count {
            transmit(Array(resend[i..<min(i + 64, resend.count)]))
            i += 64
        }
    }

    // MARK: Timers, ping

    private func onTick() {
        guard !closed else { return }
        tick &+= 1
        let now = Clock.now()
        drainAssembler(now: now)
        // Ping fast at first so RTT / clock offset settle quickly, then 5 Hz.
        let interval: UInt64 = tick < 250 ? 12 : 50
        if tick % interval == 0 { sendPing() }
    }

    private func sendPing() {
        pingID &+= 1
        var w = ByteWriter(capacity: 20)
        w.u8(PacketKind.ping.rawValue)
        w.u32(pingID)
        w.u64(Clock.nowMicros())
        w.bool(latestSentFrame != nil)
        w.u32(latestSentFrame ?? 0)
        transmit([sealer.seal(w.data)])
    }

    private func handlePing(_ plain: Data) {
        var r = ByteReader(plain)
        guard (try? r.u8()) != nil, let id = try? r.u32(), let sent = try? r.u64(), let hasVideo = try? r.bool(), let latest = try? r.u32() else { return }
        if hasVideo { assembler.noteSenderLatestFrame(latest) }
        var w = ByteWriter(capacity: 24)
        w.u8(PacketKind.pong.rawValue)
        w.u32(id)
        w.u64(sent)
        w.u64(Clock.nowMicros())
        transmit([sealer.seal(w.data)])
    }

    private func handlePong(_ plain: Data, now: Double) {
        var r = ByteReader(plain)
        guard (try? r.u8()) != nil, (try? r.u32()) != nil, let sent = try? r.u64(), let remote = try? r.u64() else { return }
        let nowMicros = Clock.nowMicros()
        guard nowMicros >= sent else { return }
        let rtt = Double(nowMicros - sent) / 1e6
        let offset = Int64(remote) - Int64(sent) - Int64((nowMicros - sent) / 2)
        rttSamples.append((rtt, offset))
        if rttSamples.count > 40 { rttSamples.removeFirst() }
        // The sample with the least delay has the least queueing noise in its offset estimate.
        let best = rttSamples.min { $0.rtt < $1.rtt }!
        assembler.rtt = best.rtt
        statsLock.withLock {
            _rtt = _rtt == 0 ? rtt : _rtt * 0.85 + rtt * 0.15
            _clockOffset = best.offset
        }
    }

    private func appendU32(_ d: inout Data, _ v: UInt32) {
        d.append(UInt8(truncatingIfNeeded: v >> 24))
        d.append(UInt8(truncatingIfNeeded: v >> 16))
        d.append(UInt8(truncatingIfNeeded: v >> 8))
        d.append(UInt8(truncatingIfNeeded: v))
    }
}
