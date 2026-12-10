import CoreGraphics
import CoreMediaIO
import CoreText
import Foundation
import IOKit.audio
import os

// The RemoteMac Camera: a virtual camera that other apps (Zoom, browsers, FaceTime…) see as a
// normal webcam.
//
// The device has two streams:
//   • a *source* stream that apps capture from, and
//   • a *sink* stream that the RemoteMac app writes decoded frames into.
// Frames arriving on the sink are forwarded untouched (same IOSurface) to the source.
// When nothing is feeding the sink, a slate is shown so the consuming app doesn't freeze.

enum CameraConstants {
    // Shared with the app (App/Sources/Host/VirtualCamera.swift). Keep in sync.
    static let deviceUUID = UUID(uuidString: "6B2F3C7E-52C4-4C0B-9D7A-52454D4F5443")!
    static let sourceStreamUUID = UUID(uuidString: "6B2F3C7E-52C4-4C0B-9D7A-52454D4F5401")!
    static let sinkStreamUUID = UUID(uuidString: "6B2F3C7E-52C4-4C0B-9D7A-52454D4F5402")!
    static let deviceName = "RemoteMac Camera"
    static let width: Int32 = 1920
    static let height: Int32 = 1080
    static let frameRate: Int32 = 30
    /// Custom device property the app polls: "1" while any app is capturing from the camera.
    static let inUseProperty = CMIOExtensionProperty(rawValue: "4cc_rmcu_glob_0000")
}

private let log = Logger(subsystem: "com.remotemac.app.camera", category: "extension")

final class CameraDeviceSource: NSObject, CMIOExtensionDeviceSource {
    private(set) var device: CMIOExtensionDevice!
    private var sourceStream: CameraSourceStream!
    private var sinkStream: CameraSinkStream!

    private let stateQueue = DispatchQueue(label: "camera.state")
    private var consumers = 0
    private var sinkActive = false
    private var sinkClient: CMIOExtensionClient?
    private var lastSinkFrame: UInt64 = 0
    private var slateTimer: DispatchSourceTimer?
    private var slate: CVPixelBuffer?
    private var formatDescription: CMFormatDescription!

    init(localizedName: String) {
        super.init()
        device = CMIOExtensionDevice(localizedName: localizedName, deviceID: CameraConstants.deviceUUID, legacyDeviceID: nil, source: self)

        CMVideoFormatDescriptionCreate(allocator: kCFAllocatorDefault, codecType: kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
                                       width: CameraConstants.width, height: CameraConstants.height, extensions: nil, formatDescriptionOut: &formatDescription)
        let frameDuration = CMTime(value: 1, timescale: CameraConstants.frameRate)
        let format = CMIOExtensionStreamFormat(formatDescription: formatDescription, maxFrameDuration: frameDuration, minFrameDuration: frameDuration, validFrameDurations: nil)

        sourceStream = CameraSourceStream(localizedName: CameraConstants.deviceName, streamID: CameraConstants.sourceStreamUUID, format: format, owner: self)
        sinkStream = CameraSinkStream(localizedName: CameraConstants.deviceName + " Input", streamID: CameraConstants.sinkStreamUUID, format: format, owner: self)
        do {
            try device.addStream(sourceStream.stream)
            try device.addStream(sinkStream.stream)
        } catch {
            fatalError("Failed to add streams: \(error.localizedDescription)")
        }
        slate = makeSlate()
    }

    // MARK: CMIOExtensionDeviceSource

    var availableProperties: Set<CMIOExtensionProperty> {
        [.deviceTransportType, .deviceModel, CameraConstants.inUseProperty]
    }

    func deviceProperties(forProperties properties: Set<CMIOExtensionProperty>) throws -> CMIOExtensionDeviceProperties {
        let p = CMIOExtensionDeviceProperties(dictionary: [:])
        if properties.contains(.deviceTransportType) { p.transportType = kIOAudioDeviceTransportTypeVirtual }
        if properties.contains(.deviceModel) { p.model = CameraConstants.deviceName }
        if properties.contains(CameraConstants.inUseProperty) {
            let inUse = stateQueue.sync { consumers > 0 }
            p.setPropertyState(CMIOExtensionPropertyState(value: (inUse ? "1" : "0") as NSString), forProperty: CameraConstants.inUseProperty)
        }
        return p
    }

    func setDeviceProperties(_ deviceProperties: CMIOExtensionDeviceProperties) throws {}

    // MARK: Source side (apps capturing from the camera)

    func consumerStarted() {
        stateQueue.async { [self] in
            consumers += 1
            log.info("consumer started (\(self.consumers))")
            if consumers == 1 { startSlateTimer() }
        }
    }

    func consumerStopped() {
        stateQueue.async { [self] in
            consumers = max(0, consumers - 1)
            log.info("consumer stopped (\(self.consumers))")
            if consumers == 0 {
                slateTimer?.cancel()
                slateTimer = nil
            }
        }
    }

    /// Shows the slate whenever the app hasn't delivered a frame recently.
    private func startSlateTimer() {
        let t = DispatchSource.makeTimerSource(flags: .strict, queue: stateQueue)
        t.schedule(deadline: .now(), repeating: 1.0 / Double(CameraConstants.frameRate), leeway: .milliseconds(2))
        t.setEventHandler { [weak self] in
            guard let self, self.consumers > 0, let slate = self.slate else { return }
            let now = clock_gettime_nsec_np(CLOCK_UPTIME_RAW)
            guard now &- self.lastSinkFrame > 400_000_000 else { return }
            var timing = CMSampleTimingInfo(duration: CMTime(value: 1, timescale: CameraConstants.frameRate),
                                            presentationTimeStamp: CMClockGetTime(CMClockGetHostTimeClock()), decodeTimeStamp: .invalid)
            var sample: CMSampleBuffer?
            guard CMSampleBufferCreateForImageBuffer(allocator: kCFAllocatorDefault, imageBuffer: slate, dataReady: true, makeDataReadyCallback: nil,
                                                     refcon: nil, formatDescription: self.formatDescription, sampleTiming: &timing, sampleBufferOut: &sample) == noErr,
                let sample else { return }
            self.sourceStream.stream.send(sample, discontinuity: [], hostTimeInNanoseconds: now)
        }
        t.resume()
        slateTimer = t
    }

    // MARK: Sink side (the RemoteMac app feeding frames)

    func sinkStarted(client: CMIOExtensionClient?) {
        stateQueue.async { [self] in
            guard let client else { return }
            sinkClient = client
            sinkActive = true
            log.info("sink started")
            consumeNext(from: client)
        }
    }

    func sinkStopped() {
        stateQueue.async { [self] in
            sinkActive = false
            sinkClient = nil
            log.info("sink stopped")
        }
    }

    private func consumeNext(from client: CMIOExtensionClient) {
        guard sinkActive else { return }
        sinkStream.stream.consumeSampleBuffer(from: client) { [weak self] sample, sequence, _, _, error in
            guard let self else { return }
            self.stateQueue.async {
                guard self.sinkActive else { return }
                if let sample {
                    let now = clock_gettime_nsec_np(CLOCK_UPTIME_RAW)
                    self.lastSinkFrame = now
                    if self.consumers > 0 {
                        self.sourceStream.stream.send(sample, discontinuity: [], hostTimeInNanoseconds: now)
                    }
                    self.sinkStream.stream.notifyScheduledOutputChanged(CMIOExtensionScheduledOutput(sequenceNumber: sequence, hostTimeInNanoseconds: now))
                    self.consumeNext(from: client)
                } else {
                    // Nothing queued (or the client went away): try again shortly instead of spinning.
                    if let error { log.debug("consume: \(error.localizedDescription, privacy: .public)") }
                    self.stateQueue.asyncAfter(deadline: .now() + .milliseconds(15)) { self.consumeNext(from: client) }
                }
            }
        }
    }

    // MARK: Slate

    /// A dark frame with a short message, drawn straight into the luma plane.
    private func makeSlate() -> CVPixelBuffer? {
        let w = Int(CameraConstants.width), h = Int(CameraConstants.height)
        var pb: CVPixelBuffer?
        let attrs: [CFString: Any] = [kCVPixelBufferIOSurfacePropertiesKey: [:] as CFDictionary]
        guard CVPixelBufferCreate(kCFAllocatorDefault, w, h, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange, attrs as CFDictionary, &pb) == kCVReturnSuccess,
              let buffer = pb else { return nil }
        CVPixelBufferLockBaseAddress(buffer, [])
        defer { CVPixelBufferUnlockBaseAddress(buffer, []) }
        guard let luma = CVPixelBufferGetBaseAddressOfPlane(buffer, 0), let chroma = CVPixelBufferGetBaseAddressOfPlane(buffer, 1) else { return nil }
        let lumaStride = CVPixelBufferGetBytesPerRowOfPlane(buffer, 0)
        memset(luma, 28, lumaStride * h)
        memset(chroma, 128, CVPixelBufferGetBytesPerRowOfPlane(buffer, 1) * CVPixelBufferGetHeightOfPlane(buffer, 1))
        if let ctx = CGContext(data: luma, width: w, height: h, bitsPerComponent: 8, bytesPerRow: lumaStride,
                               space: CGColorSpaceCreateDeviceGray(), bitmapInfo: CGImageAlphaInfo.none.rawValue) {
            func draw(_ text: String, size: CGFloat, gray: CGFloat, y: CGFloat) {
                let font = CTFontCreateWithName("HelveticaNeue-Medium" as CFString, size, nil)
                let attributes: [NSAttributedString.Key: Any] = [
                    NSAttributedString.Key(kCTFontAttributeName as String): font,
                    NSAttributedString.Key(kCTForegroundColorAttributeName as String): CGColor(gray: gray, alpha: 1),
                ]
                let line = CTLineCreateWithAttributedString(NSAttributedString(string: text, attributes: attributes))
                let bounds = CTLineGetBoundsWithOptions(line, .useOpticalBounds)
                ctx.textPosition = CGPoint(x: (CGFloat(w) - bounds.width) / 2, y: y)
                CTLineDraw(line, ctx)
            }
            draw("RemoteMac Camera", size: 64, gray: 0.78, y: CGFloat(h) / 2 + 10)
            draw("Waiting for the camera of the connected Mac", size: 34, gray: 0.5, y: CGFloat(h) / 2 - 60)
        }
        return buffer
    }
}

// MARK: - Streams

final class CameraSourceStream: NSObject, CMIOExtensionStreamSource {
    private(set) var stream: CMIOExtensionStream!
    private let format: CMIOExtensionStreamFormat
    private weak var owner: CameraDeviceSource?

    init(localizedName: String, streamID: UUID, format: CMIOExtensionStreamFormat, owner: CameraDeviceSource) {
        self.format = format
        self.owner = owner
        super.init()
        stream = CMIOExtensionStream(localizedName: localizedName, streamID: streamID, direction: .source, clockType: .hostTime, source: self)
    }

    var formats: [CMIOExtensionStreamFormat] { [format] }
    var activeFormatIndex = 0

    var availableProperties: Set<CMIOExtensionProperty> { [.streamActiveFormatIndex, .streamFrameDuration] }

    func streamProperties(forProperties properties: Set<CMIOExtensionProperty>) throws -> CMIOExtensionStreamProperties {
        let p = CMIOExtensionStreamProperties(dictionary: [:])
        if properties.contains(.streamActiveFormatIndex) { p.activeFormatIndex = 0 }
        if properties.contains(.streamFrameDuration) { p.frameDuration = CMTime(value: 1, timescale: CameraConstants.frameRate) }
        return p
    }

    func setStreamProperties(_ streamProperties: CMIOExtensionStreamProperties) throws {
        if let index = streamProperties.activeFormatIndex { activeFormatIndex = index }
    }

    func authorizedToStartStream(for client: CMIOExtensionClient) -> Bool { true }
    func startStream() throws { owner?.consumerStarted() }
    func stopStream() throws { owner?.consumerStopped() }
}

final class CameraSinkStream: NSObject, CMIOExtensionStreamSource {
    private(set) var stream: CMIOExtensionStream!
    private let format: CMIOExtensionStreamFormat
    private weak var owner: CameraDeviceSource?
    private var client: CMIOExtensionClient?

    init(localizedName: String, streamID: UUID, format: CMIOExtensionStreamFormat, owner: CameraDeviceSource) {
        self.format = format
        self.owner = owner
        super.init()
        stream = CMIOExtensionStream(localizedName: localizedName, streamID: streamID, direction: .sink, clockType: .hostTime, source: self)
    }

    var formats: [CMIOExtensionStreamFormat] { [format] }
    var activeFormatIndex = 0

    var availableProperties: Set<CMIOExtensionProperty> {
        [.streamActiveFormatIndex, .streamFrameDuration, .streamSinkBufferQueueSize, .streamSinkBuffersRequiredForStartup,
         .streamSinkBufferUnderrunCount, .streamSinkEndOfData]
    }

    func streamProperties(forProperties properties: Set<CMIOExtensionProperty>) throws -> CMIOExtensionStreamProperties {
        let p = CMIOExtensionStreamProperties(dictionary: [:])
        if properties.contains(.streamActiveFormatIndex) { p.activeFormatIndex = 0 }
        if properties.contains(.streamFrameDuration) { p.frameDuration = CMTime(value: 1, timescale: CameraConstants.frameRate) }
        if properties.contains(.streamSinkBufferQueueSize) { p.sinkBufferQueueSize = 2 }
        if properties.contains(.streamSinkBuffersRequiredForStartup) { p.sinkBuffersRequiredForStartup = 1 }
        if properties.contains(.streamSinkBufferUnderrunCount) { p.sinkBufferUnderrunCount = 0 }
        if properties.contains(.streamSinkEndOfData) { p.sinkEndOfData = 0 }
        return p
    }

    func setStreamProperties(_ streamProperties: CMIOExtensionStreamProperties) throws {
        if let index = streamProperties.activeFormatIndex { activeFormatIndex = index }
    }

    func authorizedToStartStream(for client: CMIOExtensionClient) -> Bool {
        self.client = client
        return true
    }

    func startStream() throws { owner?.sinkStarted(client: client) }
    func stopStream() throws { owner?.sinkStopped() }
}

// MARK: - Provider

final class CameraProviderSource: NSObject, CMIOExtensionProviderSource {
    private(set) var provider: CMIOExtensionProvider!
    private var deviceSource: CameraDeviceSource!

    init(clientQueue: DispatchQueue?) {
        super.init()
        provider = CMIOExtensionProvider(source: self, clientQueue: clientQueue)
        deviceSource = CameraDeviceSource(localizedName: CameraConstants.deviceName)
        do {
            try provider.addDevice(deviceSource.device)
        } catch {
            fatalError("Failed to add device: \(error.localizedDescription)")
        }
    }

    func connect(to client: CMIOExtensionClient) throws {}
    func disconnect(from client: CMIOExtensionClient) {}

    var availableProperties: Set<CMIOExtensionProperty> { [.providerManufacturer] }

    func providerProperties(forProperties properties: Set<CMIOExtensionProperty>) throws -> CMIOExtensionProviderProperties {
        let p = CMIOExtensionProviderProperties(dictionary: [:])
        if properties.contains(.providerManufacturer) { p.manufacturer = "RemoteMac" }
        return p
    }

    func setProviderProperties(_ providerProperties: CMIOExtensionProviderProperties) throws {}
}
