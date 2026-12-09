import AVFoundation
import AppKit
import CoreMedia
import QuartzCore
import RemoteMacKit

/// Puts decoded frames on the screen: one per refresh of the display, chosen by a `FramePacer`.
///
/// What makes motion look smooth is which refresh each frame lands in. Once per refresh the window
/// server puts the screen together from whatever it has been handed by then. Frames handed over as
/// they come off the network fall on either side of that moment more or less at random: two land in
/// one refresh (the first is never seen) and none in the next (the frame before is shown twice). At
/// 120 frames a second over Wi-Fi that happened many times a second, while every count of frames
/// "displayed" looked perfect.
///
/// So frames are handed over by appointment. A thread wakes shortly before each refresh, asks the
/// pacer which frame's turn it is, and gives the layer that one frame and no other. Measured with a
/// screen capture reading back numbered frames: handed over anywhere from 0.2 to 6 ms before a
/// refresh, every frame is up for exactly one refresh, provided the appointment itself is kept — which
/// an ordinary thread does not (its timed waits come back 2–4 ms late), and a real-time one does (to
/// within 0.05 ms).
///
/// The other ways of doing this were measured too. A Metal layer driven by `CAMetalDisplayLink` is as
/// even, and reports when each frame reached the glass, but takes four refreshes to get it there where
/// this takes two; a Metal layer presenting in step with the display takes three or four.
final class FramePresenter {
    /// One frame handed to the screen.
    struct Presented {
        /// When it was captured, on the host's clock (seconds).
        var capture: Double
        /// When it reaches the glass, on this Mac's clock (seconds): the second refresh after the one it
        /// was handed over before.
        var glass: Double
        var still: Bool
        /// Part of a motion and held to the pacer's schedule (see `FramePacer`).
        var paced: Bool
        /// How long it waited between being decoded and being handed over (seconds).
        var waited: Double
        var decodeMillis: Double
        var width: Int
        var height: Int
        /// The time between refreshes of the display it was shown on (seconds).
        var refreshPeriod: Double
    }

    /// How long before a refresh the frame for it is handed over. The window server takes what it has
    /// about half a millisecond after the refresh; this leaves two milliseconds in hand, and anything
    /// decoded up to this moment still makes it.
    static let handOverLead = 0.0015
    /// Refreshes between the one a frame is handed over before and the one that lights it: the window
    /// server composes the screen during the first and the display shows it at the second.
    static let refreshesToGlass = 2.0

    /// The layer the picture appears in.
    let layer = AVSampleBufferDisplayLayer()
    /// Called on the presenting thread for every frame handed to the screen.
    var onPresented: ((Presented) -> Void)?
    /// The layer stopped taking frames and was reset: the next frame has to be a keyframe.
    var onLayerFailed: (() -> Void)?

    private let lock = UnfairLock()
    private var pacer = FramePacer<DecodedFrame>() // guarded by lock
    private var lastArrival = Clock.now() // guarded by lock
    private var asleep = false // guarded by lock
    private var stopped = true // guarded by lock
    private var run = 0 // guarded by lock: which start() the presenting thread belongs to
    // The display's refreshes, as told by the view's display link (guarded by lock).
    private var refreshAt: Double = 0
    private var refreshPeriod: Double = 0
    private var fallbackPeriod = 1.0 / 60

    private let wake = DispatchSemaphore(value: 0)
    private var thread: Thread? // whoever starts and stops the presenter

    // Presenting thread only.
    private var formatDescription: CMVideoFormatDescription?
    private var lastSlot: Double = 0

    init() {
        layer.videoGravity = .resize
        layer.isOpaque = true
        layer.backgroundColor = NSColor.black.cgColor
        // No implicit animations: the picture must follow its frame exactly when the window is resized.
        layer.actions = ["bounds": NSNull(), "position": NSNull(), "contents": NSNull(), "contentsScale": NSNull(), "frame": NSNull()]
    }

    // MARK: Control (any thread)

    /// What the pacer has done with the frames so far.
    var pacing: FramePacer<DecodedFrame>.Stats { lock.withLock { pacer.stats } }

    /// Hold frames to an even schedule (see `FramePacer`), or show each at the first refresh after it arrives.
    func setSmooth(_ smooth: Bool) {
        lock.withLock {
            guard pacer.settings.smooth != smooth else { return }
            pacer.settings.smooth = smooth
            pacer.reset()
        }
    }

    /// How often the screen refreshes, for as long as the display itself has not said (see `refresh`).
    func setDisplayFPS(_ fps: Int) {
        lock.withLock { fallbackPeriod = 1 / Double(min(max(fps, 30), 240)) }
    }

    /// The display refreshed at `timestamp` and will next at `target` (a display link's two times). The
    /// refreshes between calls are worked out from the last one heard of, so it does not matter if the
    /// thread the link runs on is held up.
    func refresh(timestamp: Double, target: Double) {
        let period = target - timestamp
        guard period > 1.0 / 500, period < 1.0 / 20 else { return }
        lock.withLock {
            refreshAt = target
            refreshPeriod = period
        }
    }

    /// A frame has been decoded. Called on the decoder's thread, in order.
    func enqueue(_ frame: DecodedFrame) {
        let now = Clock.now()
        let wakeUp: Bool = lock.withLock {
            guard !stopped else { return false }
            pacer.push(frame, capture: Double(frame.captureTimeMicros) / 1e6, ready: now, still: frame.still)
            lastArrival = now
            let was = asleep
            asleep = false
            return was
        }
        if wakeUp { wake.signal() }
    }

    func start() {
        guard thread == nil else { return }
        let run: Int = lock.withLock {
            stopped = false
            asleep = false
            lastArrival = Clock.now()
            self.run += 1
            return self.run
        }
        let thread = Thread { [weak self] in
            Thread.current.name = "remotemac.viewer.present"
            FramePresenter.makeCurrentThreadRealTime()
            while let self, self.presentNext(run: run) {}
        }
        thread.qualityOfService = .userInteractive
        self.thread = thread
        thread.start()
    }

    func stop() {
        guard thread != nil else { return }
        thread = nil
        let wakeUp: Bool = lock.withLock {
            stopped = true
            pacer.reset()
            let was = asleep
            asleep = false
            return was
        }
        if wakeUp { wake.signal() }
    }

    // MARK: Every refresh (presenting thread)

    private enum Next {
        case stop
        case sleep
        case slot(refresh: Double, period: Double)
    }

    /// Waits for the next appointment and keeps it. False once the presenter has been stopped (or
    /// stopped and started again, which leaves the presenting to a new thread).
    private func presentNext(run: Int) -> Bool {
        let lead = FramePresenter.handOverLead
        let last = lastSlot
        let next: Next = lock.withLock {
            if stopped || run != self.run { return .stop }
            let now = Clock.now()
            // Nothing to show and nothing coming: no need to wake a hundred times a second.
            if pacer.isEmpty, now - lastArrival > 1 {
                asleep = true
                return .sleep
            }
            let period = refreshPeriod > 0 ? refreshPeriod : fallbackPeriod
            let origin = refreshPeriod > 0 ? refreshAt : 0
            var refresh = origin + ((now + lead - origin) / period).rounded(.up) * period
            // The display's account of its refreshes shifts by microseconds from one report to the next:
            // never keep two appointments for one refresh.
            if refresh < last + period * 0.5 { refresh += period }
            return .slot(refresh: refresh, period: period)
        }
        switch next {
        case .stop:
            return false
        case .sleep:
            wake.wait()
            return true
        case .slot(var refresh, let period):
            lastSlot = refresh
            FramePresenter.wait(until: refresh - lead)
            let now = Clock.now()
            // Held up past the moment (the Mac was asleep, say)? Then it is a later refresh's turn.
            if now > refresh { refresh += ((now - refresh) / period).rounded(.up) * period }
            let glass = refresh + FramePresenter.refreshesToGlass * period
            guard let frame = lock.withLock({ stopped || run != self.run ? nil : pacer.take(grid: glass, now: now, period: period) }) else { return true }
            guard handOver(frame.payload) else { return true }
            onPresented?(Presented(capture: frame.capture, glass: glass, still: frame.still, paced: frame.paced, waited: frame.waited,
                                   decodeMillis: frame.payload.decodeMillis, width: frame.payload.width, height: frame.payload.height, refreshPeriod: period))
            return true
        }
    }

    private func handOver(_ frame: DecodedFrame) -> Bool {
        if formatDescription == nil || !CMVideoFormatDescriptionMatchesImageBuffer(formatDescription!, imageBuffer: frame.pixelBuffer) {
            var description: CMFormatDescription?
            CMVideoFormatDescriptionCreateForImageBuffer(allocator: nil, imageBuffer: frame.pixelBuffer, formatDescriptionOut: &description)
            formatDescription = description
        }
        guard let formatDescription else { return false }
        var timing = CMSampleTimingInfo(duration: .invalid, presentationTimeStamp: CMClockGetTime(CMClockGetHostTimeClock()), decodeTimeStamp: .invalid)
        var sample: CMSampleBuffer?
        guard CMSampleBufferCreateForImageBuffer(allocator: nil, imageBuffer: frame.pixelBuffer, dataReady: true, makeDataReadyCallback: nil, refcon: nil,
                                                 formatDescription: formatDescription, sampleTiming: &timing, sampleBufferOut: &sample) == noErr, let sample else { return false }
        // The layer is not to do any timing of its own: this frame, at the next refresh.
        if let attachments = CMSampleBufferGetSampleAttachmentsArray(sample, createIfNecessary: true), CFArrayGetCount(attachments) > 0 {
            let dict = unsafeBitCast(CFArrayGetValueAtIndex(attachments, 0), to: CFMutableDictionary.self)
            CFDictionarySetValue(dict, Unmanaged.passUnretained(kCMSampleAttachmentKey_DisplayImmediately).toOpaque(), Unmanaged.passUnretained(kCFBooleanTrue).toOpaque())
        }
        let renderer = layer.sampleBufferRenderer
        if renderer.status == .failed {
            renderer.flush()
            onLayerFailed?()
        }
        renderer.enqueue(sample)
        return true
    }

    // MARK: Keeping time

    private static let ticksPerSecond: Double = {
        var timebase = mach_timebase_info_data_t()
        mach_timebase_info(&timebase)
        return 1e9 * Double(timebase.denom) / Double(timebase.numer)
    }()

    /// Sleeps until `time` on `Clock`'s scale.
    private static func wait(until time: Double) {
        mach_wait_until(UInt64(max(0, time) * ticksPerSecond))
    }

    /// Timed waits on an ordinary thread come back milliseconds late, which is the whole margin this
    /// has to work with. A real-time thread's are honoured to within tens of microseconds; in return it
    /// promises to want very little of the processor (half a millisecond per refresh at most; a frame
    /// takes a fraction of that to hand over).
    private static func makeCurrentThreadRealTime() {
        var policy = thread_time_constraint_policy_data_t(period: UInt32(ticksPerSecond / 120), computation: UInt32(ticksPerSecond * 0.0005),
                                                          constraint: UInt32(ticksPerSecond * 0.0015), preemptible: 1)
        let count = mach_msg_type_number_t(MemoryLayout<thread_time_constraint_policy_data_t>.size / MemoryLayout<integer_t>.size)
        let result = withUnsafeMutablePointer(to: &policy) {
            $0.withMemoryRebound(to: integer_t.self, capacity: Int(count)) {
                thread_policy_set(pthread_mach_thread_np(pthread_self()), thread_policy_flavor_t(THREAD_TIME_CONSTRAINT_POLICY), $0, count)
            }
        }
        if result != KERN_SUCCESS { Log.error("could not make the presenting thread real-time (\(result)): frames may be shown unevenly") }
    }
}
