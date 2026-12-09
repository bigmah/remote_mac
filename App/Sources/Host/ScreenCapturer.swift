import CoreMedia
import Foundation
import RemoteMacKit
import ScreenCaptureKit

/// Captures one display (and system audio) with ScreenCaptureKit.
///
/// Frames are delivered straight from the window server as IOSurface-backed buffers in the
/// encoder's native pixel format, scaled on the GPU to the requested size, and only when
/// something on screen actually changed.
final class ScreenCapturer: NSObject, SCStreamOutput, SCStreamDelegate {
    struct Config: Equatable {
        /// The stream never exceeds this many pixels in either dimension.
        var maxWidth: Int
        var maxHeight: Int
        var fps: Int
        var showCursor: Bool
        var pixelFormat: OSType
    }

    struct Geometry: Equatable {
        var displayID: CGDirectDisplayID
        /// Display bounds in the global coordinate space (points), used to place injected input.
        var bounds: CGRect
        var streamWidth: Int
        var streamHeight: Int
        /// How often the display refreshes (Hz): the most frames per second there can be to capture.
        var refreshRate: Double
    }

    /// (pixel buffer, capture time in `Clock` microseconds). Called on the capture queue.
    var onFrame: ((CVPixelBuffer, UInt64) -> Void)?
    /// System audio as delivered by ScreenCaptureKit (48 kHz float, usually planar stereo).
    var onAudio: ((CMSampleBuffer) -> Void)?
    var onStopped: ((Error?) -> Void)?

    private var stream: SCStream?
    private var display: SCDisplay?
    private var scale: CGFloat = 1
    private let videoQueue = DispatchQueue(label: "remotemac.capture.video", qos: .userInteractive)
    private let audioQueue = DispatchQueue(label: "remotemac.capture.audio", qos: .userInteractive)
    /// Read from the session's queues while the capture is being changed.
    private(set) var geometry: Geometry? {
        get { geometryLock.withLock { _geometry } }
        set { geometryLock.withLock { _geometry = newValue } }
    }
    private let geometryLock = UnfairLock()
    private var _geometry: Geometry?
    private(set) var config: Config?
    private var appliedInterval = CMTime.invalid

    /// `displayID` nil means the main display.
    func start(config: Config, displayID: CGDirectDisplayID? = nil) async throws -> Geometry {
        let display = try await findDisplay(displayID)
        self.display = display
        let filter = SCContentFilter(display: display, excludingWindows: [])
        scale = CGFloat(filter.pointPixelScale)
        if scale <= 0 { scale = 1 }

        let streamConfig = makeStreamConfiguration(config, display: display)
        let stream = SCStream(filter: filter, configuration: streamConfig, delegate: self)
        try stream.addStreamOutput(self, type: .screen, sampleHandlerQueue: videoQueue)
        try stream.addStreamOutput(self, type: .audio, sampleHandlerQueue: audioQueue)
        // The first frames can arrive before the call below returns: whoever reads the geometry when they
        // do must already find it.
        let g = makeGeometry(display, streamConfig)
        geometry = g
        self.stream = stream
        do {
            try await stream.startCapture()
        } catch {
            self.stream = nil
            geometry = nil
            throw error
        }
        self.config = config
        appliedInterval = streamConfig.minimumFrameInterval
        return g
    }

    private func findDisplay(_ displayID: CGDirectDisplayID?) async throws -> SCDisplay {
        let wanted = displayID ?? CGMainDisplayID()
        // A display that has only just appeared or changed size can take a moment to be listed as it now is.
        for attempt in 0..<10 {
            let content = try await SCShareableContent.excludingDesktopWindows(false, onScreenWindowsOnly: false)
            if let display = content.displays.first(where: { $0.displayID == wanted }) {
                let bounds = CGDisplayBounds(wanted)
                if attempt == 9 || (display.width == Int(bounds.width) && display.height == Int(bounds.height)) { return display }
            } else if displayID == nil || attempt == 9 {
                if let any = content.displays.first { return any }
                break
            }
            try await Task.sleep(nanoseconds: 50_000_000)
        }
        throw NSError(domain: "RemoteMac", code: 1, userInfo: [NSLocalizedDescriptionKey: "No display available to capture"])
    }

    private func makeGeometry(_ display: SCDisplay, _ streamConfig: SCStreamConfiguration) -> Geometry {
        Geometry(displayID: display.displayID, bounds: CGDisplayBounds(display.displayID),
                 streamWidth: streamConfig.width, streamHeight: streamConfig.height, refreshRate: ScreenCapturer.refreshRate(of: display.displayID))
    }

    static func refreshRate(of display: CGDirectDisplayID) -> Double {
        let reported = CGDisplayCopyDisplayMode(display)?.refreshRate ?? 0
        return reported > 1 ? reported : 60 // some panels report 0: they run at 60
    }

    /// The least time the system is to leave between two frames, which is how a frame rate is asked for.
    ///
    /// When every refresh of the display is wanted, the limit is half a refresh, so that nothing the
    /// display does can count as "too soon": a limit of just under one refresh leaves it to the system
    /// to drop a frame whenever two refreshes come a little close together, which a display made in
    /// software has every reason to do.
    ///
    /// When fewer are wanted, it is slightly less than the period asked for. The system's rule is not a
    /// plain "no sooner than": an exact 1/60 s on a 120 Hz display gives an uneven 16.7 / 25 ms cadence
    /// (visible judder), and a limit well under the period lets extra frames through (13.3 ms gives 71
    /// frames a second, not 60); with about 8% of slack every second refresh passes, evenly.
    static func minimumFrameInterval(fps: Int, refreshRate: Double) -> CMTime {
        let fps = max(fps, 1)
        if Double(fps) >= refreshRate * 0.95, refreshRate > 1 {
            return CMTime(value: CMTimeValue((500_000 / refreshRate).rounded()), timescale: 1_000_000)
        }
        return CMTime(value: 100, timescale: CMTimeScale(fps * 108))
    }

    /// Change resolution / frame rate / cursor visibility — or the display being captured, or follow it
    /// to a new size — without tearing the stream down. `displayID` nil means the main display.
    func update(config: Config, displayID: CGDirectDisplayID? = nil) async throws -> Geometry {
        guard let stream, let current = display else { throw NSError(domain: "RemoteMac", code: 2, userInfo: [NSLocalizedDescriptionKey: "Capture is not running"]) }
        let target = try await findDisplay(displayID)
        let moved = target.displayID != current.displayID || target.width != current.width || target.height != current.height
        var filter: SCContentFilter?
        var newScale = scale
        if moved {
            let f = SCContentFilter(display: target, excludingWindows: [])
            filter = f
            newScale = f.pointPixelScale > 0 ? CGFloat(f.pointPixelScale) : 1
        }
        let streamConfig = makeStreamConfiguration(config, display: target, scale: newScale)
        // Nothing to do if the stream would come out exactly the same (no new encoder, no keyframe).
        if !moved, let old = self.config, let g = geometry, old.fps == config.fps, old.showCursor == config.showCursor, old.pixelFormat == config.pixelFormat,
           g.streamWidth == streamConfig.width, g.streamHeight == streamConfig.height, streamConfig.minimumFrameInterval == appliedInterval {
            self.config = config
            // The display may have changed in ways that leave the stream alone (its refresh rate).
            let fresh = makeGeometry(target, streamConfig)
            geometry = fresh
            return fresh
        }
        // Frames in the new shape can arrive before the calls below return: whoever reads the geometry
        // when they do must already find the new one.
        let before = (display, scale, geometry)
        display = target
        scale = newScale
        let g = makeGeometry(target, streamConfig)
        geometry = g
        do {
            if let filter { try await stream.updateContentFilter(filter) }
            try await stream.updateConfiguration(streamConfig)
        } catch {
            (display, scale, geometry) = before
            throw error
        }
        self.config = config
        appliedInterval = streamConfig.minimumFrameInterval
        return g
    }

    func stop() async {
        guard let stream else { return }
        self.stream = nil
        try? await stream.stopCapture()
    }

    private func makeStreamConfiguration(_ config: Config, display: SCDisplay, scale: CGFloat? = nil) -> SCStreamConfiguration {
        let scale = scale ?? self.scale
        let pixelWidth = CGFloat(display.width) * scale
        let pixelHeight = CGFloat(display.height) * scale
        // Fit inside the viewer's request; never upscale.
        let fit = min(1, CGFloat(max(config.maxWidth, 320)) / pixelWidth, CGFloat(max(config.maxHeight, 200)) / pixelHeight)
        let c = SCStreamConfiguration()
        c.width = max(2, Int((pixelWidth * fit / 2).rounded()) * 2)
        c.height = max(2, Int((pixelHeight * fit / 2).rounded()) * 2)
        c.minimumFrameInterval = ScreenCapturer.minimumFrameInterval(fps: config.fps, refreshRate: ScreenCapturer.refreshRate(of: display.displayID))
        c.pixelFormat = config.pixelFormat
        c.colorSpaceName = CGColorSpace.sRGB
        c.colorMatrix = CGDisplayStream.yCbCrMatrix_ITU_R_709_2
        c.showsCursor = config.showCursor
        // Surfaces of headroom: we hold one to re-encode while the screen is still, and the encoder works on
        // up to two at once (it is pipelined). Running out would stall the capture.
        c.queueDepth = 6
        c.capturesAudio = true
        c.sampleRate = Int(AudioWire.sampleRate)
        c.channelCount = 2
        c.excludesCurrentProcessAudio = true
        return c
    }

    // MARK: SCStreamOutput

    func stream(_ stream: SCStream, didOutputSampleBuffer sampleBuffer: CMSampleBuffer, of type: SCStreamOutputType) {
        guard sampleBuffer.isValid else { return }
        switch type {
        case .screen:
            let attachments = CMSampleBufferGetSampleAttachmentsArray(sampleBuffer, createIfNecessary: false) as? [[SCStreamFrameInfo: Any]]
            let status = (attachments?.first?[.status] as? Int).flatMap(SCFrameStatus.init(rawValue:))
            guard status == .complete, let pixelBuffer = sampleBuffer.imageBuffer else {
                if Log.mirrorToStderr { debugCount(status, pts: nil) }
                return
            }
            let pts = sampleBuffer.presentationTimeStamp
            if Log.mirrorToStderr { debugCount(status, pts: pts.seconds) }
            let micros = pts.isValid ? UInt64(max(0, pts.seconds) * 1e6) : Clock.nowMicros()
            onFrame?(pixelBuffer, micros)
        case .audio:
            onAudio?(sampleBuffer)
        default:
            break
        }
    }

    private var debugCounts: [Int: Int] = [:]
    private var debugGaps: [Int: Int] = [:]
    private var debugLastPTS: Double = 0
    private var debugSince = Clock.now()

    /// Diagnostics (REMOTEMAC_LOG=1): per second, how many frames of each status the system delivered
    /// and the spacing between changed frames (ms → count).
    private func debugCount(_ status: SCFrameStatus?, pts: Double?) {
        debugCounts[status?.rawValue ?? -1, default: 0] += 1
        if let pts {
            if debugLastPTS > 0 { debugGaps[Int(((pts - debugLastPTS) * 1000).rounded()), default: 0] += 1 }
            debugLastPTS = pts
        }
        let now = Clock.now()
        guard now - debugSince >= 1 else { return }
        Log.debug("capture/s: " + debugCounts.sorted { $0.key < $1.key }.map { "status\($0.key)=\($0.value)" }.joined(separator: " ")
            + "  gaps " + debugGaps.sorted { $0.key < $1.key }.map { "\($0.key)ms×\($0.value)" }.joined(separator: " "))
        debugCounts.removeAll()
        debugGaps.removeAll()
        debugSince = now
    }

    // MARK: SCStreamDelegate

    func stream(_ stream: SCStream, didStopWithError error: Error) {
        guard stream === self.stream else { return } // one we stopped ourselves, to start another
        Log.error("screen capture stopped: \(error.localizedDescription)")
        self.stream = nil
        onStopped?(error)
    }
}
