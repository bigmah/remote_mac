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
    private(set) var geometry: Geometry?
    private(set) var config: Config?

    func start(config: Config, displayID: CGDirectDisplayID? = nil) async throws -> Geometry {
        let content = try await SCShareableContent.excludingDesktopWindows(false, onScreenWindowsOnly: false)
        let wanted = displayID ?? CGMainDisplayID()
        guard let display = content.displays.first(where: { $0.displayID == wanted }) ?? content.displays.first else {
            throw NSError(domain: "RemoteMac", code: 1, userInfo: [NSLocalizedDescriptionKey: "No display available to capture"])
        }
        self.display = display
        let filter = SCContentFilter(display: display, excludingWindows: [])
        scale = CGFloat(filter.pointPixelScale)
        if scale <= 0 { scale = 1 }

        let streamConfig = makeStreamConfiguration(config, display: display)
        let stream = SCStream(filter: filter, configuration: streamConfig, delegate: self)
        try stream.addStreamOutput(self, type: .screen, sampleHandlerQueue: videoQueue)
        try stream.addStreamOutput(self, type: .audio, sampleHandlerQueue: audioQueue)
        try await stream.startCapture()
        self.stream = stream
        self.config = config
        let g = makeGeometry(display, streamConfig)
        geometry = g
        return g
    }

    private func makeGeometry(_ display: SCDisplay, _ streamConfig: SCStreamConfiguration) -> Geometry {
        let reported = CGDisplayCopyDisplayMode(display.displayID)?.refreshRate ?? 0
        return Geometry(displayID: display.displayID, bounds: CGDisplayBounds(display.displayID),
                        streamWidth: streamConfig.width, streamHeight: streamConfig.height,
                        refreshRate: reported > 1 ? reported : 60) // some panels report 0: they run at 60
    }

    /// Change resolution / frame rate / cursor visibility without tearing the stream down.
    func update(config: Config) async throws -> Geometry {
        guard let stream, let display else { throw NSError(domain: "RemoteMac", code: 2, userInfo: [NSLocalizedDescriptionKey: "Capture is not running"]) }
        let streamConfig = makeStreamConfiguration(config, display: display)
        // Nothing to do if the stream would come out exactly the same (no new encoder, no keyframe).
        if let old = self.config, let g = geometry, old.fps == config.fps, old.showCursor == config.showCursor, old.pixelFormat == config.pixelFormat,
           g.streamWidth == streamConfig.width, g.streamHeight == streamConfig.height {
            self.config = config
            return g
        }
        try await stream.updateConfiguration(streamConfig)
        self.config = config
        let g = makeGeometry(display, streamConfig)
        geometry = g
        return g
    }

    func stop() async {
        guard let stream else { return }
        self.stream = nil
        try? await stream.stopCapture()
    }

    private func makeStreamConfiguration(_ config: Config, display: SCDisplay) -> SCStreamConfiguration {
        let pixelWidth = CGFloat(display.width) * scale
        let pixelHeight = CGFloat(display.height) * scale
        // Fit inside the viewer's request; never upscale.
        let fit = min(1, CGFloat(max(config.maxWidth, 320)) / pixelWidth, CGFloat(max(config.maxHeight, 200)) / pixelHeight)
        let c = SCStreamConfiguration()
        c.width = max(2, Int((pixelWidth * fit / 2).rounded()) * 2)
        c.height = max(2, Int((pixelHeight * fit / 2).rounded()) * 2)
        // Ask for slightly less than one frame period. The system drops any frame that arrives even a hair
        // early, so an exact 1/60 s on a 120 Hz display gives an uneven 16.7 / 25 ms cadence (visible judder);
        // with ~8% slack every second refresh passes and the spacing is even.
        c.minimumFrameInterval = CMTime(value: 100, timescale: CMTimeScale(max(1, config.fps) * 108))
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
        Log.error("screen capture stopped: \(error.localizedDescription)")
        self.stream = nil
        onStopped?(error)
    }
}
