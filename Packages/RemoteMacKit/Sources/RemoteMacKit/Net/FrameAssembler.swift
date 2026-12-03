import Foundation

/// Datagram kinds on the media (UDP) flow. First byte of every decrypted datagram.
enum PacketKind: UInt8 {
    case video = 1
    case audio = 2
    case nack = 3
    case ping = 4
    case pong = 5
    case hello = 6
    case helloAck = 7
}

/// Splits one encoded frame into MTU-sized datagrams.
/// Header: [kind][flags][frameID u32][index u16][count u16]
public enum VideoPacketizer {
    public static let headerSize = 10
    /// Keeps a sealed datagram under 1232 bytes, the IPv6 minimum-MTU payload, so the stream
    /// never fragments on Wi-Fi, Ethernet or a WireGuard/Tailscale tunnel.
    public static let defaultMaxPayload = 1160

    public static func packetize(frame: Data, frameID: UInt32, keyframe: Bool, maxPayload: Int = defaultMaxPayload) -> [Data] {
        let count = max(1, (frame.count + maxPayload - 1) / maxPayload)
        precondition(count <= Int(UInt16.max), "frame too large to packetize")
        var out: [Data] = []
        out.reserveCapacity(count)
        frame.withUnsafeBytes { (raw: UnsafeRawBufferPointer) in
            for i in 0..<count {
                let start = i * maxPayload
                let len = min(maxPayload, frame.count - start)
                var d = Data(capacity: headerSize + len)
                d.append(PacketKind.video.rawValue)
                d.append(keyframe ? 1 : 0)
                d.append(UInt8(truncatingIfNeeded: frameID >> 24))
                d.append(UInt8(truncatingIfNeeded: frameID >> 16))
                d.append(UInt8(truncatingIfNeeded: frameID >> 8))
                d.append(UInt8(truncatingIfNeeded: frameID))
                d.append(UInt8(truncatingIfNeeded: i >> 8))
                d.append(UInt8(truncatingIfNeeded: i))
                d.append(UInt8(truncatingIfNeeded: count >> 8))
                d.append(UInt8(truncatingIfNeeded: count))
                if len > 0, let base = raw.baseAddress {
                    d.append(base.advanced(by: start).assumingMemoryBound(to: UInt8.self), count: len)
                }
                out.append(d)
            }
        }
        return out
    }
}

public struct NackEntry: Equatable {
    public var frameID: UInt32
    /// Missing fragment indices. Empty means "send the whole frame again" (nothing of it arrived).
    public var indices: [UInt16]
    public init(frameID: UInt32, indices: [UInt16]) {
        self.frameID = frameID
        self.indices = indices
    }
}

/// Reassembles video frames from datagrams and decides what to ask the sender for.
///
/// Every frame except a keyframe depends on the one before it, so frames are released
/// strictly in order. Holes are repaired with NACKs (a LAN round trip is a few ms, far
/// cheaper than a keyframe); if a hole can't be repaired in time the assembler gives up,
/// asks for a keyframe and resynchronises on it.
///
/// Pure logic with an injected clock, so it can be unit-tested without a network.
public final class FrameAssembler {
    public struct Frame {
        public let id: UInt32
        public let keyframe: Bool
        public let data: Data
    }

    public struct Output {
        public var frames: [Frame] = []
        public var nacks: [NackEntry] = []
        public var needKeyframe = false
    }

    public struct Stats {
        public var packetsReceived: UInt32 = 0
        public var duplicatePackets: UInt32 = 0
        public var packetsNacked: UInt32 = 0
        public var framesDelivered: UInt32 = 0
        public var keyframeRequests: UInt32 = 0
        public var framesSkipped: UInt32 = 0
    }

    private final class Partial {
        let count: Int
        let keyframe: Bool
        var parts: [Data?]
        var received = 0
        var lastPacket: Double
        var maxIndex = 0
        var nackTimes: [UInt16: Double] = [:]
        init(count: Int, keyframe: Bool, now: Double) {
            self.count = count
            self.keyframe = keyframe
            parts = [Data?](repeating: nil, count: count)
            lastPacket = now
        }
        var complete: Bool { received == count }
    }

    // Tunables (seconds).
    /// How long the tail of a frame may be outstanding with nothing newer arriving before we NACK it.
    public var tailDelay = 0.006
    /// A frame known only from the sender's heartbeat may still be in flight; wait this long before NACKing it.
    public var heartbeatGrace = 0.025
    /// Holes this many fragments behind the newest fragment of a frame are treated as lost, not reordered.
    public var reorderWindow = 8
    public var minNackInterval = 0.012
    /// How long delivery may stay blocked on a hole before we stop repairing and ask for a keyframe.
    public var giveUpAfter = 0.30
    public var keyframeRequestInterval = 0.35
    public var maxBufferedFrames: UInt32 = 120
    /// Latest round-trip estimate; widens the re-NACK interval on slow paths.
    public var rtt = 0.004

    public private(set) var stats = Stats()

    private var partials: [UInt32: Partial] = [:]
    private var missing: [UInt32: (noticed: Double, lastNack: Double)] = [:] // frames with no packets at all
    private var highestPacketFrame: UInt32 = 0
    private var nextDeliver: UInt32 = 0
    private var started = false
    private var waitingForKeyframe = true
    private var highestSeen: UInt32 = 0
    private var anySeen = false
    private var anyPacket = false
    private var stallSince: Double?
    private var lastKeyframeRequest = -Double.infinity

    public init() {}

    private var nackInterval: Double { max(minNackInterval, rtt * 1.5) }

    /// Feed one video datagram (without the kind byte already stripped: pass the whole plaintext).
    public func ingest(_ packet: Data, now: Double) {
        guard packet.count >= VideoPacketizer.headerSize else { return }
        let s = packet.startIndex
        let keyframe = packet[s + 1] & 1 != 0
        let frameID = UInt32(packet[s + 2]) << 24 | UInt32(packet[s + 3]) << 16 | UInt32(packet[s + 4]) << 8 | UInt32(packet[s + 5])
        let index = Int(packet[s + 6]) << 8 | Int(packet[s + 7])
        let count = Int(packet[s + 8]) << 8 | Int(packet[s + 9])
        guard count > 0, index < count else { return }
        stats.packetsReceived &+= 1

        if started, !waitingForKeyframe, frameID < nextDeliver {
            stats.duplicatePackets &+= 1 // late retransmit of something already delivered
            return
        }
        if !anySeen || frameID > highestSeen { highestSeen = frameID }
        if !anyPacket || frameID > highestPacketFrame { highestPacketFrame = frameID }
        anySeen = true
        anyPacket = true

        let partial: Partial
        if let existing = partials[frameID] {
            guard existing.count == count else { return }
            partial = existing
        } else {
            partial = Partial(count: count, keyframe: keyframe, now: now)
            partials[frameID] = partial
            missing.removeValue(forKey: frameID)
        }
        if partial.parts[index] == nil {
            partial.parts[index] = packet.subdata(in: (s + VideoPacketizer.headerSize)..<packet.endIndex)
            partial.received += 1
        } else {
            stats.duplicatePackets &+= 1
        }
        partial.lastPacket = now
        if index > partial.maxIndex { partial.maxIndex = index }
    }

    /// The sender periodically reports the newest frame it has sent, so a frame whose every
    /// packet was lost (with nothing after it, e.g. the screen went idle) is still noticed.
    public func noteSenderLatestFrame(_ frameID: UInt32) {
        guard started || anySeen else {
            // Nothing has arrived at all yet; make the first frame show up as missing.
            highestSeen = frameID
            anySeen = true
            return
        }
        if frameID > highestSeen { highestSeen = frameID }
    }

    /// Forget everything and wait for the next keyframe (e.g. the decoder reported an error).
    public func resync() {
        waitingForKeyframe = true
        stallSince = nil
        for (id, p) in partials where !p.keyframe { partials.removeValue(forKey: id) }
        missing.removeAll()
    }

    /// Call after ingesting and on a timer (every few ms) to collect deliverable frames and requests.
    public func process(now: Double) -> Output {
        var out = Output()

        // A complete keyframe ahead of the delivery point makes everything before it irrelevant.
        var newestKey: UInt32?
        for (id, p) in partials where p.keyframe && p.complete {
            if waitingForKeyframe || !started || id > nextDeliver {
                if newestKey == nil || id > newestKey! { newestKey = id }
            }
        }
        if let key = newestKey {
            for id in partials.keys where id < key {
                partials.removeValue(forKey: id)
                stats.framesSkipped &+= 1
            }
            for id in missing.keys where id < key { missing.removeValue(forKey: id) }
            nextDeliver = key
            started = true
            waitingForKeyframe = false
            stallSince = nil
        }

        if started, !waitingForKeyframe {
            while let p = partials[nextDeliver], p.complete {
                out.frames.append(Frame(id: nextDeliver, keyframe: p.keyframe, data: assemble(p)))
                partials.removeValue(forKey: nextDeliver)
                stats.framesDelivered &+= 1
                nextDeliver &+= 1
                stallSince = nil
            }
        }

        if waitingForKeyframe {
            // A keyframe that is still streaming in is the answer to our request (or the very
            // first frame); don't ask for another one on top of it.
            var keyInFlight = false
            for p in partials.values where p.keyframe && !p.complete && now - p.lastPacket < 0.1 { keyInFlight = true }
            if anySeen, !keyInFlight, now - lastKeyframeRequest >= keyframeRequestInterval {
                out.needKeyframe = true
                lastKeyframeRequest = now
                stats.keyframeRequests &+= 1
            }
            // A keyframe that is partly here is still worth repairing.
            for (id, p) in partials where p.keyframe && !p.complete {
                requestMissing(id: id, partial: p, laterArrived: id < highestSeen, now: now, into: &out)
            }
            // Don't hoard delta frames we will never be able to decode.
            if partials.count > Int(maxBufferedFrames) {
                for (id, p) in partials where !p.keyframe { partials.removeValue(forKey: id) }
            }
            return out
        }

        guard anySeen, highestSeen >= nextDeliver else { return out }

        // Delivery is blocked on `nextDeliver`.
        if stallSince == nil { stallSince = now }
        let span = highestSeen - nextDeliver
        if span > maxBufferedFrames || now - (stallSince ?? now) > giveUpAfter {
            waitingForKeyframe = true
            stallSince = nil
            for (id, p) in partials where !p.keyframe { partials.removeValue(forKey: id) }
            missing.removeAll()
            out.needKeyframe = true
            lastKeyframeRequest = now
            stats.keyframeRequests &+= 1
            return out
        }

        var id = nextDeliver
        while id <= highestSeen {
            if let p = partials[id] {
                if !p.complete { requestMissing(id: id, partial: p, laterArrived: id < highestSeen, now: now, into: &out) }
            } else {
                var m = missing[id] ?? (noticed: now, lastNack: -Double.infinity)
                // Packets from a newer frame prove this one was sent and lost. If we only know
                // about it from the heartbeat it may simply not have landed yet.
                let proven = anyPacket && id < highestPacketFrame
                if (proven || now - m.noticed >= heartbeatGrace), now - m.lastNack >= nackInterval {
                    out.nacks.append(NackEntry(frameID: id, indices: []))
                    if m.lastNack == -Double.infinity { stats.packetsNacked &+= 1 }
                    m.lastNack = now
                }
                missing[id] = m
            }
            if id == UInt32.max { break }
            id += 1
        }
        return out
    }

    private func requestMissing(id: UInt32, partial p: Partial, laterArrived: Bool, now: Double, into out: inout Output) {
        // Everything is fair game once newer frames are arriving or the frame has gone quiet.
        // While it is still streaming in, only holes well behind its newest fragment count.
        let limit = (laterArrived || now - p.lastPacket >= tailDelay) ? p.count : max(0, p.maxIndex - reorderWindow)
        guard limit > 0 else { return }
        let interval = nackInterval
        var indices: [UInt16] = []
        for i in 0..<limit where p.parts[i] == nil {
            let key = UInt16(i)
            if let last = p.nackTimes[key] {
                guard now - last >= interval else { continue }
            } else {
                stats.packetsNacked &+= 1
            }
            p.nackTimes[key] = now
            indices.append(key)
            if indices.count == 200 { break } // keep the NACK in one datagram; the rest follows next round
        }
        guard !indices.isEmpty else { return }
        out.nacks.append(NackEntry(frameID: id, indices: indices))
    }

    private func assemble(_ p: Partial) -> Data {
        if p.count == 1 { return p.parts[0]! }
        var total = 0
        for part in p.parts { total += part!.count }
        var d = Data(capacity: total)
        for part in p.parts { d.append(part!) }
        return d
    }
}

/// Recently sent video datagrams (already sealed), kept so NACKs can be answered.
struct RetransmitCache {
    private var frames: [UInt32: (time: Double, packets: [Data])] = [:]
    private var order: [UInt32] = []
    var maxAge = 1.5
    var maxFrames = 400

    mutating func store(frameID: UInt32, packets: [Data], now: Double) {
        frames[frameID] = (now, packets)
        order.append(frameID)
        while let first = order.first, order.count > maxFrames || now - (frames[first]?.time ?? now) > maxAge {
            frames.removeValue(forKey: first)
            order.removeFirst()
        }
    }

    func packets(for entry: NackEntry) -> [Data] {
        guard let f = frames[entry.frameID] else { return [] }
        if entry.indices.isEmpty { return f.packets }
        return entry.indices.compactMap { Int($0) < f.packets.count ? f.packets[Int($0)] : nil }
    }
}
