import Foundation

/// In-process `DatagramLink` pair with configurable loss, delay and jitter.
/// Used by the test-suite and `rmbench` to exercise the transport without a network.
public final class LoopbackLink: DatagramLink {
    public struct Impairment {
        public var lossRate: Double
        public var delay: Double
        public var jitter: Double
        /// Real links add jitter without shuffling packets; set this to let them overtake each other.
        public var allowReordering: Bool
        public init(lossRate: Double = 0, delay: Double = 0, jitter: Double = 0, allowReordering: Bool = false) {
            self.lossRate = lossRate
            self.delay = delay
            self.jitter = jitter
            self.allowReordering = allowReordering
        }
    }

    public var onReceive: ((Data) -> Void)?
    public var impairment: Impairment
    public private(set) var sent = 0
    public private(set) var dropped = 0
    private weak var peer: LoopbackLink?
    private let peerQueue: DispatchQueue
    private var rng: SystemRandomNumberGenerator = .init()
    private var closed = false
    private var lastDelivery: Double = 0

    private init(impairment: Impairment, peerQueue: DispatchQueue) {
        self.impairment = impairment
        self.peerQueue = peerQueue
    }

    /// `a` delivers to `b` on `queueB` and vice versa.
    public static func pair(queueA: DispatchQueue, queueB: DispatchQueue, impairment: Impairment = .init()) -> (a: LoopbackLink, b: LoopbackLink) {
        let a = LoopbackLink(impairment: impairment, peerQueue: queueB)
        let b = LoopbackLink(impairment: impairment, peerQueue: queueA)
        a.peer = b
        b.peer = a
        return (a, b)
    }

    public func send(_ datagrams: [Data]) {
        guard !closed else { return }
        for d in datagrams {
            sent += 1
            if impairment.lossRate > 0, Double.random(in: 0..<1, using: &rng) < impairment.lossRate {
                dropped += 1
                continue
            }
            var wait = impairment.delay + (impairment.jitter > 0 ? Double.random(in: 0..<impairment.jitter, using: &rng) : 0)
            if wait > 0, !impairment.allowReordering {
                let now = Clock.now()
                let at = max(now + wait, lastDelivery + 0.000_001)
                lastDelivery = at
                wait = at - now
            }
            let deliver = { [weak peer] in
                guard let peer, !peer.closed else { return }
                peer.onReceive?(d)
            }
            if wait > 0 {
                peerQueue.asyncAfter(deadline: .now() + wait, execute: deliver)
            } else {
                peerQueue.async(execute: deliver)
            }
        }
    }

    public func close() { closed = true }
}

/// A real link made to behave like a worse one: what arrives over it is held back, dropped or stalled
/// first. Lets the whole app be tried against Wi-Fi-like conditions on one Mac, where the network
/// between host and viewer is otherwise perfect.
public final class ImpairedLink: DatagramLink {
    public struct Impairment {
        /// The chance that an arriving datagram is lost (0…1).
        public var lossRate: Double
        /// Each arriving datagram is held up by a random time up to this (seconds), without overtaking
        /// the one before it — so a frame's packets bunch up and frames arrive unevenly, as over Wi-Fi.
        public var jitter: Double
        /// Every `stallEvery` seconds nothing arrives for `stall` seconds, then everything at once.
        public var stall: Double
        public var stallEvery: Double
        public init(lossRate: Double = 0, jitter: Double = 0, stall: Double = 0, stallEvery: Double = 2.5) {
            self.lossRate = lossRate
            self.jitter = jitter
            self.stall = stall
            self.stallEvery = stallEvery
        }
    }

    public var onReceive: ((Data) -> Void)?
    private let link: DatagramLink
    private let queue: DispatchQueue
    private let impairment: Impairment
    private var rng = SystemRandomNumberGenerator()
    private var lastDelivery: Double = 0
    private var stalledUntil: Double = 0
    private var nextStall: Double = 0
    private var closed = false
    /// Held back, in the order they arrived (their times never decrease); `head` is the next to go.
    private var held: [(at: Double, datagram: Data)] = []
    private var head = 0
    private var releaseScheduled = false

    /// `queue` is the one the wrapped link delivers on (the transport's).
    public init(_ link: DatagramLink, queue: DispatchQueue, impairment: Impairment) {
        self.link = link
        self.queue = queue
        self.impairment = impairment
        link.onReceive = { [weak self] datagram in self?.arrived(datagram) }
    }

    public func send(_ datagrams: [Data]) { link.send(datagrams) }

    public func close() {
        closed = true
        link.close()
    }

    private func arrived(_ datagram: Data) {
        guard !closed else { return }
        if impairment.lossRate > 0, Double.random(in: 0..<1, using: &rng) < impairment.lossRate { return }
        let now = Clock.now()
        if impairment.stall > 0, now >= nextStall {
            if nextStall > 0 { stalledUntil = now + impairment.stall }
            nextStall = now + impairment.stallEvery
        }
        var at = now + (impairment.jitter > 0 ? Double.random(in: 0..<impairment.jitter, using: &rng) : 0)
        at = max(at, stalledUntil, lastDelivery) // never before the one ahead of it: nothing overtakes
        lastDelivery = at
        if head == held.count, at <= now {
            onReceive?(datagram)
            return
        }
        held.append((at, datagram))
        scheduleRelease(now: now)
    }

    /// Timers that are due microseconds apart may fire in either order, so there is one timer at a time,
    /// for the datagram at the front, and whatever is due goes out in the order it came in.
    private func scheduleRelease(now: Double) {
        guard !releaseScheduled, head < held.count else { return }
        releaseScheduled = true
        queue.asyncAfter(deadline: .now() + max(0, held[head].at - now)) { [weak self] in self?.release() }
    }

    private func release() {
        releaseScheduled = false
        guard !closed else { return }
        let now = Clock.now()
        while head < held.count, held[head].at <= now + 0.0001 {
            let datagram = held[head].datagram
            head += 1
            onReceive?(datagram)
        }
        if head == held.count {
            held.removeAll(keepingCapacity: true)
            head = 0
        } else if head > 1024 {
            held.removeFirst(head)
            head = 0
        }
        scheduleRelease(now: Clock.now())
    }
}
