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
