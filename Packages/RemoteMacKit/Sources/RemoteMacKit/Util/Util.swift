import Foundation
import os

/// Monotonic clock shared by everything that timestamps media. Same timebase as
/// `mach_absolute_time` / `CACurrentMediaTime`, so it lines up with ScreenCaptureKit
/// and Core Audio host times.
public enum Clock {
    @inline(__always) public static func nowNanos() -> UInt64 { clock_gettime_nsec_np(CLOCK_UPTIME_RAW) }
    @inline(__always) public static func nowMicros() -> UInt64 { nowNanos() / 1000 }
    @inline(__always) public static func now() -> Double { Double(nowNanos()) / 1e9 }
}

/// Small, allocation-free lock that is safe to take briefly on real-time threads.
public final class UnfairLock: @unchecked Sendable {
    private let l: os_unfair_lock_t
    public init() {
        l = .allocate(capacity: 1)
        l.initialize(to: os_unfair_lock())
    }
    deinit {
        l.deinitialize(count: 1)
        l.deallocate()
    }
    @inline(__always) public func lock() { os_unfair_lock_lock(l) }
    @inline(__always) public func unlock() { os_unfair_lock_unlock(l) }
    @inline(__always) public func withLock<T>(_ body: () throws -> T) rethrows -> T {
        os_unfair_lock_lock(l)
        defer { os_unfair_lock_unlock(l) }
        return try body()
    }
}

public enum Log {
    private static let logger = Logger(subsystem: "com.remotemac.app", category: "app")
    public static var mirrorToStderr = ProcessInfo.processInfo.environment["REMOTEMAC_LOG"] != nil

    public static func info(_ message: @autoclosure () -> String) {
        let m = message()
        logger.info("\(m, privacy: .public)")
        if mirrorToStderr { FileHandle.standardError.write(Data("[info] \(m)\n".utf8)) }
    }
    public static func error(_ message: @autoclosure () -> String) {
        let m = message()
        logger.error("\(m, privacy: .public)")
        if mirrorToStderr { FileHandle.standardError.write(Data("[error] \(m)\n".utf8)) }
    }
    public static func debug(_ message: @autoclosure () -> String) {
        let m = message()
        logger.debug("\(m, privacy: .public)")
        if mirrorToStderr { FileHandle.standardError.write(Data("[debug] \(m)\n".utf8)) }
    }
}

/// Rolling rate/percentile helper for the stats overlay.
public struct RollingStat {
    private var samples: [Double] = []
    private let capacity: Int
    public init(capacity: Int = 240) { self.capacity = capacity }
    public mutating func add(_ v: Double) {
        samples.append(v)
        if samples.count > capacity { samples.removeFirst(samples.count - capacity) }
    }
    public var isEmpty: Bool { samples.isEmpty }
    public var mean: Double { samples.isEmpty ? 0 : samples.reduce(0, +) / Double(samples.count) }
    public func percentile(_ p: Double) -> Double {
        guard !samples.isEmpty else { return 0 }
        let s = samples.sorted()
        return s[Swift.min(s.count - 1, Int(Double(s.count) * p))]
    }
    public var max: Double { samples.max() ?? 0 }
    public var min: Double { samples.min() ?? 0 }
    public mutating func reset() { samples.removeAll(keepingCapacity: true) }
}
