import AVFoundation
import CoreMediaIO
import Foundation
import RemoteMacKit
import Security
import SystemExtensions
import VideoToolbox

enum VirtualCameraConstants {
    // Shared with native/CameraExtension/CameraProvider.swift. Keep in sync.
    static let deviceUID = "6B2F3C7E-52C4-4C0B-9D7A-52454D4F5443"
    static let width = 1920
    static let height = 1080
    static let inUseSelector: CMIOObjectPropertySelector = fourCC("rmcu")
    static var extensionIdentifier: String { (Bundle.main.bundleIdentifier ?? "com.remotemac.app") + ".CameraExtension" }

    static func fourCC(_ s: String) -> UInt32 {
        s.utf8.reduce(0) { $0 << 8 | UInt32($1) }
    }
}

/// Installs / removes the camera system extension that ships inside the app bundle.
final class CameraExtensionInstaller: NSObject, OSSystemExtensionRequestDelegate {
    enum Status: Equatable {
        case unknown
        case notInstalled
        case needsApproval
        case installed
        case failed(String)
    }

    /// Called on the main queue.
    var onStatus: ((Status) -> Void)?
    private var pendingIsUninstall = false

    /// True when this build can install the extension: it is in the bundle, and the app is signed by a
    /// developer team (the system refuses system extensions from ad-hoc signed apps).
    static var isBundled: Bool {
        let url = Bundle.main.bundleURL.appendingPathComponent("Contents/Library/SystemExtensions/\(VirtualCameraConstants.extensionIdentifier).systemextension")
        return hasTeamSignature && FileManager.default.fileExists(atPath: url.path)
    }

    private static let hasTeamSignature: Bool = {
        var code: SecCode?
        guard SecCodeCopySelf([], &code) == errSecSuccess, let code else { return false }
        var staticCode: SecStaticCode?
        guard SecCodeCopyStaticCode(code, [], &staticCode) == errSecSuccess, let staticCode else { return false }
        var info: CFDictionary?
        guard SecCodeCopySigningInformation(staticCode, SecCSFlags(rawValue: kSecCSSigningInformation), &info) == errSecSuccess,
              let fields = info as? [String: Any] else { return false }
        return (fields[kSecCodeInfoTeamIdentifier as String] as? String)?.isEmpty == false
    }()

    func install() {
        pendingIsUninstall = false
        let request = OSSystemExtensionRequest.activationRequest(forExtensionWithIdentifier: VirtualCameraConstants.extensionIdentifier, queue: .main)
        request.delegate = self
        OSSystemExtensionManager.shared.submitRequest(request)
    }

    func uninstall() {
        pendingIsUninstall = true
        let request = OSSystemExtensionRequest.deactivationRequest(forExtensionWithIdentifier: VirtualCameraConstants.extensionIdentifier, queue: .main)
        request.delegate = self
        OSSystemExtensionManager.shared.submitRequest(request)
    }

    func request(_ request: OSSystemExtensionRequest, actionForReplacingExtension existing: OSSystemExtensionProperties,
                 withExtension ext: OSSystemExtensionProperties) -> OSSystemExtensionRequest.ReplacementAction {
        .replace
    }

    func requestNeedsUserApproval(_ request: OSSystemExtensionRequest) {
        onStatus?(.needsApproval)
    }

    func request(_ request: OSSystemExtensionRequest, didFinishWithResult result: OSSystemExtensionRequest.Result) {
        onStatus?(pendingIsUninstall ? .notInstalled : .installed)
    }

    func request(_ request: OSSystemExtensionRequest, didFailWithError error: Error) {
        let ns = error as NSError
        var message = ns.localizedDescription
        if ns.domain == OSSystemExtensionErrorDomain {
            switch OSSystemExtensionError.Code(rawValue: ns.code) {
            case .unsupportedParentBundleLocation: message = "Move RemoteMac to the Applications folder first."
            case .extensionNotFound: message = "This build doesn't include the camera extension."
            case .codeSignatureInvalid, .validationFailed: message = "The camera extension isn't signed for this Mac."
            case .requestCanceled: message = "Cancelled."
            default: break
            }
        }
        onStatus?(.failed(message))
    }
}

/// Finds the RemoteMac Camera device and pushes decoded frames into its sink stream.
/// All methods are called from one queue (the session's camera queue).
final class VirtualCameraFeeder {
    private var deviceID: CMIODeviceID = 0
    private var sinkStreamID: CMIOStreamID = 0
    private var queue: CMSimpleQueue?
    private var started = false
    /// Whether an app had the camera open when that was last found out, when that was while
    /// the camera is being fed, and when this last stopped feeding it (uptime, in seconds).
    private var wanted = false
    private var looked: TimeInterval?
    private var stopped: TimeInterval?
    /// How often a camera that is being fed is looked at for an app still showing it, how long
    /// the feed is closed to look, and for how long after this stops feeding the system may
    /// still count it. With nobody else the system says so 4 to 5 ms after the sink closes
    /// (measured); with somebody it never does, and `lookFor` is how long that's waited for.
    private static let lookEvery: TimeInterval = 2
    private static let lookFor: TimeInterval = 0.030
    private static let settlesIn: TimeInterval = 0.100
    private var transfer: VTPixelTransferSession?
    private var pool: CVPixelBufferPool?
    private var formatDescription: CMFormatDescription?

    /// Is the virtual camera present on this Mac at all?
    static var isAvailable: Bool { findDevice() != nil }

    private static func objectIDs(of object: CMIOObjectID, selector: CMIOObjectPropertySelector) -> [CMIOObjectID] {
        var address = CMIOObjectPropertyAddress(mSelector: selector, mScope: CMIOObjectPropertyScope(kCMIOObjectPropertyScopeGlobal),
                                                mElement: CMIOObjectPropertyElement(kCMIOObjectPropertyElementMain))
        var size: UInt32 = 0
        guard CMIOObjectGetPropertyDataSize(object, &address, 0, nil, &size) == noErr, size > 0 else { return [] }
        var ids = [CMIOObjectID](repeating: 0, count: Int(size) / MemoryLayout<CMIOObjectID>.size)
        var used: UInt32 = 0
        guard CMIOObjectGetPropertyData(object, &address, 0, nil, size, &used, &ids) == noErr else { return [] }
        return Array(ids.prefix(Int(used) / MemoryLayout<CMIOObjectID>.size))
    }

    private static func stringProperty(of object: CMIOObjectID, selector: CMIOObjectPropertySelector) -> String? {
        var address = CMIOObjectPropertyAddress(mSelector: selector, mScope: CMIOObjectPropertyScope(kCMIOObjectPropertyScopeGlobal),
                                                mElement: CMIOObjectPropertyElement(kCMIOObjectPropertyElementMain))
        guard CMIOObjectHasProperty(object, &address) else { return nil }
        var value: Unmanaged<CFString>?
        var used: UInt32 = 0
        let size = UInt32(MemoryLayout<Unmanaged<CFString>?>.size)
        guard CMIOObjectGetPropertyData(object, &address, 0, nil, size, &used, &value) == noErr, let value else { return nil }
        return value.takeRetainedValue() as String
    }

    private static func findDevice() -> CMIODeviceID? {
        for id in objectIDs(of: CMIOObjectID(kCMIOObjectSystemObject), selector: CMIOObjectPropertySelector(kCMIOHardwarePropertyDevices)) {
            if stringProperty(of: id, selector: CMIOObjectPropertySelector(kCMIODevicePropertyDeviceUID)) == VirtualCameraConstants.deviceUID {
                return id
            }
        }
        return nil
    }

    private static func numberProperty(of object: CMIOObjectID, selector: Int) -> UInt32? {
        var address = CMIOObjectPropertyAddress(mSelector: CMIOObjectPropertySelector(selector), mScope: CMIOObjectPropertyScope(kCMIOObjectPropertyScopeGlobal),
                                                mElement: CMIOObjectPropertyElement(kCMIOObjectPropertyElementMain))
        guard CMIOObjectHasProperty(object, &address) else { return nil }
        var value: UInt32 = 0
        var used: UInt32 = 0
        guard CMIOObjectGetPropertyData(object, &address, 0, nil, 4, &used, &value) == noErr, used == 4 else { return nil }
        return value
    }

    /// Whether any program at all has one of the camera's streams going: an app that shows its
    /// picture, or one that feeds it.
    private static func runningSomewhere(_ device: CMIODeviceID) -> Bool {
        numberProperty(of: device, selector: kCMIODevicePropertyDeviceIsRunningSomewhere) == 1
    }

    /// Whether this program has.
    private static func runningHere(_ device: CMIODeviceID) -> Bool {
        numberProperty(of: device, selector: kCMIODevicePropertyDeviceIsRunning) == 1
    }

    /// Whether an app has the virtual camera open, to be asked a few times a second: what the
    /// host tells its viewer, which sends its camera while it's so.
    ///
    /// The system says whether anyone has the camera going, and that is the answer until this
    /// feeds it. From then on the system's answer counts the feeding too, so every couple of
    /// seconds the sink is closed for a moment to see whether anyone is left, and opened again:
    /// under a frame's time with nobody, a frame's with somebody, and the extension goes on
    /// showing the last picture meanwhile.
    ///
    /// The extension's own count of the apps that have it open (`inUseSelector`) isn't asked.
    /// macOS gives a program the answer it first got for as long as it runs unless the extension
    /// announces each change, and one that doesn't may be what is installed.
    func isWanted() -> Bool {
        let now = ProcessInfo.processInfo.systemUptime
        guard started else {
            guard let device = VirtualCameraFeeder.findDevice() else { return false }
            // For a few milliseconds after this stops feeding, the system still counts it: until
            // that's over, what was last found out stands.
            let settled = stopped.map { now - $0 >= VirtualCameraFeeder.settlesIn } ?? true
            if settled, !VirtualCameraFeeder.runningHere(device) {
                wanted = VirtualCameraFeeder.runningSomewhere(device)
            }
            return wanted
        }
        if let looked, now - looked < VirtualCameraFeeder.lookEvery { return wanted }
        let device = deviceID
        close()
        let closed = ProcessInfo.processInfo.systemUptime
        var found = true
        while ProcessInfo.processInfo.systemUptime - closed < VirtualCameraFeeder.lookFor {
            if !VirtualCameraFeeder.runningSomewhere(device) {
                found = false
                break
            }
            usleep(1000)
        }
        // If it won't open again, the next frame's `start` tries.
        open()
        wanted = found
        looked = ProcessInfo.processInfo.systemUptime
        return found
    }

    /// Open the sink. Safe to call repeatedly; returns whether frames can be sent.
    @discardableResult
    func start() -> Bool {
        if started { return true }
        // Whoever has this started says an app wants the camera, or will have it regardless:
        // that's looked into after a while, not at once.
        looked = ProcessInfo.processInfo.systemUptime
        return open()
    }

    @discardableResult
    private func open() -> Bool {
        guard let device = VirtualCameraFeeder.findDevice() else { return false }
        let streams = VirtualCameraFeeder.objectIDs(of: device, selector: CMIOObjectPropertySelector(kCMIODevicePropertyStreams))
        // The extension adds the source stream first and the sink second.
        guard streams.count >= 2 else { return false }
        let sink = streams[1]
        var unmanagedQueue: Unmanaged<CMSimpleQueue>?
        let status = CMIOStreamCopyBufferQueue(sink, { _, _, _ in }, nil, &unmanagedQueue)
        guard status == noErr, let unmanagedQueue else {
            Log.error("virtual camera: CMIOStreamCopyBufferQueue failed \(status)")
            return false
        }
        let startStatus = CMIODeviceStartStream(device, sink)
        guard startStatus == noErr else {
            Log.error("virtual camera: CMIODeviceStartStream failed \(startStatus)")
            return false
        }
        queue = unmanagedQueue.takeRetainedValue()
        deviceID = device
        sinkStreamID = sink
        started = true
        Log.info("virtual camera sink started")
        return true
    }

    func stop() {
        if started { stopped = ProcessInfo.processInfo.systemUptime }
        close()
        looked = nil
    }

    private func close() {
        guard started else { return }
        CMIODeviceStopStream(deviceID, sinkStreamID)
        queue = nil
        started = false
    }

    /// Hand one decoded camera frame to the virtual camera. Scales / converts if it isn't
    /// already 1920×1080 4:2:0 (the extension's one advertised format).
    func send(_ source: CVPixelBuffer) {
        guard started, let queue else { return }
        guard CMSimpleQueueGetCount(queue) < CMSimpleQueueGetCapacity(queue) else { return }
        let w = VirtualCameraConstants.width, h = VirtualCameraConstants.height
        var buffer = source
        if CVPixelBufferGetWidth(source) != w || CVPixelBufferGetHeight(source) != h ||
            CVPixelBufferGetPixelFormatType(source) != kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange || CVPixelBufferGetIOSurface(source) == nil {
            guard let converted = convert(source) else { return }
            buffer = converted
        }
        if formatDescription == nil || !CMVideoFormatDescriptionMatchesImageBuffer(formatDescription!, imageBuffer: buffer) {
            var fd: CMFormatDescription?
            CMVideoFormatDescriptionCreateForImageBuffer(allocator: nil, imageBuffer: buffer, formatDescriptionOut: &fd)
            formatDescription = fd
        }
        guard let formatDescription else { return }
        var timing = CMSampleTimingInfo(duration: CMTime(value: 1, timescale: 30), presentationTimeStamp: CMClockGetTime(CMClockGetHostTimeClock()), decodeTimeStamp: .invalid)
        var sample: CMSampleBuffer?
        guard CMSampleBufferCreateForImageBuffer(allocator: nil, imageBuffer: buffer, dataReady: true, makeDataReadyCallback: nil, refcon: nil,
                                                 formatDescription: formatDescription, sampleTiming: &timing, sampleBufferOut: &sample) == noErr, let sample else { return }
        // The queue takes ownership of one retain; the extension's consumer releases it.
        let pointer = UnsafeMutableRawPointer(Unmanaged.passRetained(sample).toOpaque())
        if CMSimpleQueueEnqueue(queue, element: pointer) != noErr {
            Unmanaged<CMSampleBuffer>.fromOpaque(pointer).release()
        }
    }

    private func convert(_ source: CVPixelBuffer) -> CVPixelBuffer? {
        if pool == nil {
            let attrs: [CFString: Any] = [
                kCVPixelBufferWidthKey: VirtualCameraConstants.width,
                kCVPixelBufferHeightKey: VirtualCameraConstants.height,
                kCVPixelBufferPixelFormatTypeKey: kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
                kCVPixelBufferIOSurfacePropertiesKey: [:] as CFDictionary,
            ]
            CVPixelBufferPoolCreate(nil, nil, attrs as CFDictionary, &pool)
        }
        if transfer == nil {
            VTPixelTransferSessionCreate(allocator: nil, pixelTransferSessionOut: &transfer)
            if let transfer {
                // Letterbox rather than stretch if the source camera isn't 16:9.
                VTSessionSetProperty(transfer, key: kVTPixelTransferPropertyKey_ScalingMode, value: kVTScalingMode_Letterbox)
            }
        }
        guard let pool, let transfer else { return nil }
        var out: CVPixelBuffer?
        guard CVPixelBufferPoolCreatePixelBuffer(nil, pool, &out) == kCVReturnSuccess, let out else { return nil }
        guard VTPixelTransferSessionTransferImage(transfer, from: source, to: out) == noErr else { return nil }
        return out
    }
}
