import Foundation
import Network

public enum RemoteMacService {
    public static let bonjourType = "_remotemac._tcp"
    public static let defaultPort: UInt16 = 47823
}

public struct DiscoveredHost: Identifiable, Hashable {
    public let name: String
    public let endpoint: NWEndpoint
    public var id: String { name }
}

/// Finds hosts advertising on the local network.
public final class HostBrowser {
    private var browser: NWBrowser?
    private let queue = DispatchQueue(label: "remotemac.browser")
    /// Called on the main queue whenever the set of visible hosts changes.
    public var onChange: (([DiscoveredHost]) -> Void)?

    public init() {}

    public func start(excludingName: String? = nil) {
        stop()
        let params = NWParameters()
        params.includePeerToPeer = false
        let b = NWBrowser(for: .bonjour(type: RemoteMacService.bonjourType, domain: nil), using: params)
        b.browseResultsChangedHandler = { [weak self] results, _ in
            var hosts: [DiscoveredHost] = []
            for r in results {
                if case let .service(name, _, _, _) = r.endpoint, name != excludingName {
                    hosts.append(DiscoveredHost(name: name, endpoint: r.endpoint))
                }
            }
            hosts.sort { $0.name.localizedCaseInsensitiveCompare($1.name) == .orderedAscending }
            DispatchQueue.main.async { self?.onChange?(hosts) }
        }
        b.start(queue: queue)
        browser = b
    }

    public func stop() {
        browser?.cancel()
        browser = nil
    }
}

/// Turns receiver feedback into an encoder bitrate. Backs off quickly when the path shows
/// loss or queueing delay (latency is what the user feels).
///
/// Going back up, it climbs fast while it is well below any rate that has caused trouble — a clean
/// path reaches its ceiling within seconds — but once it nears the rate at which the path last
/// choked it waits and then creeps, because every probe past the limit is a visible hitch.
public struct BitrateController {
    public private(set) var current: Int
    public var minimum: Int
    public var maximum: Int
    /// After congestion, how long to sit just below the rate that caused it before probing past it.
    public var holdBelowKnee: Double = 10
    /// Trouble older than this says nothing about the path as it is now.
    public var kneeMemory: Double = 40
    private var lastDecrease = -Double.infinity
    private var lastIncrease = -Double.infinity
    /// The rate at which the path last showed congestion.
    private var knee: Int?

    public init(start: Int, minimum: Int, maximum: Int) {
        self.minimum = minimum
        self.maximum = max(minimum, maximum)
        current = min(max(start, minimum), self.maximum)
    }

    public mutating func setMaximum(_ value: Int) {
        maximum = max(minimum, value)
        current = min(current, maximum)
    }

    /// Returns the new bitrate if it changed.
    public mutating func update(lossFraction: Double, excessDelayMs: Double, now: Double) -> Int? {
        let before = current
        let congested = lossFraction > 0.03 || excessDelayMs > 35
        let clear = lossFraction < 0.005 && excessDelayMs < 12
        if congested {
            if now - lastDecrease > 0.6 {
                knee = current
                let factor = (lossFraction > 0.10 || excessDelayMs > 120) ? 0.6 : 0.8
                current = max(minimum, Int(Double(current) * factor))
                lastDecrease = now
            }
        } else if clear, now - lastDecrease > 2.0, now - lastIncrease > 0.5 {
            let sinceTrouble = now - lastDecrease
            let nearKnee = sinceTrouble < kneeMemory && knee.map { Double(current) >= Double($0) * 0.85 } == true
            if !nearKnee {
                current = min(maximum, Int(Double(current) * 1.15) + 250_000)
                lastIncrease = now
            } else if sinceTrouble > holdBelowKnee {
                current = min(maximum, Int(Double(current) * 1.02) + 50_000)
                lastIncrease = now
            }
        }
        return current == before ? nil : current
    }
}

/// Tracks how much longer frames take to arrive than the best the path has shown,
/// i.e. queueing delay building up somewhere between capture and reassembly.
public struct DelayEstimator {
    private var window: [(time: Double, transit: Double)] = []
    private var smoothed: Double = 0
    private let windowSeconds: Double

    public init(windowSeconds: Double = 10) { self.windowSeconds = windowSeconds }

    /// `transitMs` = arrival time − capture time, with both on the same clock.
    public mutating func add(transitMs: Double, now: Double) {
        window.append((now, transitMs))
        while let first = window.first, now - first.time > windowSeconds { window.removeFirst() }
        let base = window.min { $0.transit < $1.transit }?.transit ?? transitMs
        let excess = max(0, transitMs - base)
        smoothed = smoothed * 0.9 + excess * 0.1
    }

    public var excessMs: Double { smoothed }
    public var baselineMs: Double { window.min { $0.transit < $1.transit }?.transit ?? 0 }
}
