import CoreMedia
import CoreVideo
import Foundation
import VideoToolbox

public struct EncoderSettings: Equatable {
    public var width: Int
    public var height: Int
    public var fps: Int
    public var bitrate: Int
    public var codec: VideoCodec
    /// 4:4:4 chroma (HEVC only). Falls back to 4:2:0 if the hardware refuses.
    public var chroma444: Bool
    public init(width: Int, height: Int, fps: Int, bitrate: Int, codec: VideoCodec = .hevc, chroma444: Bool = false) {
        self.width = width
        self.height = height
        self.fps = fps
        self.bitrate = bitrate
        self.codec = codec
        self.chroma444 = chroma444
    }
}

public struct EncodedFrame {
    /// Self-describing payload (see `FrameHeader`), ready for `MediaTransport.sendVideoFrame`.
    public let payload: Data
    public let keyframe: Bool
    public let captureTimeMicros: UInt64
    public let encodeMillis: Double
}

/// Header prepended to every encoded frame. Keyframes carry the parameter sets in-band so a
/// receiver can (re)build its decoder from any keyframe.
///
/// [flags u8][captureTime u64][width u16][height u16] ( [setCount u8] { [len u16][bytes] }* )? [NAL data…]
struct FrameHeader {
    static let flagKeyframe: UInt8 = 1
    static let flagHEVC: UInt8 = 2
    static let flag444: UInt8 = 4

    var keyframe: Bool
    var codec: VideoCodec
    var chroma444: Bool
    var captureTimeMicros: UInt64
    var width: Int
    var height: Int
    var parameterSets: [Data]
}

public enum VideoFrameInfo {
    /// Capture timestamp (sender's clock, microseconds) of an encoded frame payload, without decoding it.
    public static func captureTimeMicros(of payload: Data) -> UInt64? {
        guard payload.count >= 9 else { return nil }
        var r = ByteReader(payload)
        _ = try? r.u8()
        return try? r.u64()
    }
}

public enum VideoError: Error {
    case sessionCreation(OSStatus)
    case malformedFrame
}

/// Hardware video encoder tuned for interactive streaming: no B-frames, no look-ahead,
/// keyframes only on request, one frame in → one frame out.
public final class VideoEncoder {
    public private(set) var settings: EncoderSettings
    /// What the encoder actually produces (may differ from the request after fallback).
    public private(set) var chroma444 = false
    private var session: VTCompressionSession?
    private let lock = UnfairLock()
    private var pendingKeyframe = true
    private var invalidated = false

    /// Called on a VideoToolbox thread, in encode order.
    public var onEncoded: ((EncodedFrame) -> Void)?

    public init(settings: EncoderSettings) throws {
        self.settings = settings
        var want444 = settings.chroma444 && settings.codec == .hevc
        var status = createSession(chroma444: want444)
        if status != noErr, want444 {
            want444 = false
            status = createSession(chroma444: false)
        }
        guard status == noErr else { throw VideoError.sessionCreation(status) }
        chroma444 = want444
    }

    deinit { invalidate() }

    private func createSession(chroma444: Bool) -> OSStatus {
        let codecType: CMVideoCodecType = settings.codec == .hevc ? kCMVideoCodecType_HEVC : kCMVideoCodecType_H264
        // Prefer the hardware encoder but don't fail on machines without one.
        let spec: [CFString: Any] = [kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder: true]
        var s: VTCompressionSession?
        let status = VTCompressionSessionCreate(allocator: nil, width: Int32(settings.width), height: Int32(settings.height), codecType: codecType,
                                                encoderSpecification: spec as CFDictionary, imageBufferAttributes: nil, compressedDataAllocator: nil,
                                                outputCallback: nil, refcon: nil, compressionSessionOut: &s)
        guard status == noErr, let session = s else { return status == noErr ? -1 : status }

        func set(_ key: CFString, _ value: Any) -> OSStatus { VTSessionSetProperty(session, key: key, value: value as CFTypeRef) }

        if chroma444 {
            // Not in the public headers but listed by the encoder's supported-property dictionary.
            guard set(kVTCompressionPropertyKey_ProfileLevel, "HEVC_Main444_AutoLevel" as CFString) == noErr else {
                VTCompressionSessionInvalidate(session)
                return kVTPropertyNotSupportedErr
            }
        } else if settings.codec == .hevc {
            _ = set(kVTCompressionPropertyKey_ProfileLevel, kVTProfileLevel_HEVC_Main_AutoLevel)
        } else {
            _ = set(kVTCompressionPropertyKey_ProfileLevel, kVTProfileLevel_H264_High_AutoLevel)
            _ = set(kVTCompressionPropertyKey_H264EntropyMode, kVTH264EntropyMode_CABAC)
        }
        _ = set(kVTCompressionPropertyKey_RealTime, true)
        _ = set(kVTCompressionPropertyKey_AllowFrameReordering, false)
        _ = set(kVTCompressionPropertyKey_MaxFrameDelayCount, 0)
        _ = set(kVTCompressionPropertyKey_AllowOpenGOP, false)
        // Keyframes are large and add latency; only send them when the receiver asks.
        _ = set(kVTCompressionPropertyKey_MaxKeyFrameInterval, 1_000_000)
        _ = set(kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration, 0)
        // The hardware encoder only works as fast as it is told it has to. Told to expect 60 fps it takes
        // its time on some frames (measured at 1440p: encode p95 14.5 ms); told 120 it is consistently
        // quick (p95 8.3 ms) at the same bitrate — rate control follows the real timestamps, not this hint.
        // Faster, steadier encodes are what keep frame spacing even on the viewer.
        _ = set(kVTCompressionPropertyKey_ExpectedFrameRate, max(120, settings.fps))
        // Same idea: a high real-time ceiling favours per-frame speed (4K: ~13 ms instead of ~16 ms).
        if #available(macOS 15.0, *) {
            _ = set(kVTCompressionPropertyKey_MaximumRealTimeFrameRate, max(120, settings.fps))
        }
        _ = set(kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality, true)
        _ = set(kVTCompressionPropertyKey_ColorPrimaries, kCVImageBufferColorPrimaries_ITU_R_709_2)
        _ = set(kVTCompressionPropertyKey_TransferFunction, kCVImageBufferTransferFunction_ITU_R_709_2)
        _ = set(kVTCompressionPropertyKey_YCbCrMatrix, kCVImageBufferYCbCrMatrix_ITU_R_709_2)
        applyBitrate(settings.bitrate, to: session)
        VTCompressionSessionPrepareToEncodeFrames(session)
        self.session = session
        return noErr
    }

    private func applyBitrate(_ bitrate: Int, to session: VTCompressionSession) {
        VTSessionSetProperty(session, key: kVTCompressionPropertyKey_AverageBitRate, value: bitrate as CFNumber)
        // Hard ceiling over a short window so a burst of screen change can't flood the link.
        let limits: [Int] = [bitrate * 2 / 8, 1]
        VTSessionSetProperty(session, key: kVTCompressionPropertyKey_DataRateLimits, value: limits as CFArray)
    }

    public func setBitrate(_ bitrate: Int) {
        lock.withLock {
            guard let session, !invalidated, bitrate != settings.bitrate else { return }
            settings.bitrate = bitrate
            applyBitrate(bitrate, to: session)
        }
    }

    /// The next encoded frame will be a keyframe.
    public func requestKeyframe() {
        lock.withLock { pendingKeyframe = true }
    }

    /// Submit a frame. Returns false if the encoder rejected it.
    @discardableResult
    public func encode(_ pixelBuffer: CVPixelBuffer, captureTimeMicros: UInt64) -> Bool {
        let (session, key): (VTCompressionSession?, Bool) = lock.withLock {
            let k = pendingKeyframe
            pendingKeyframe = false
            return (invalidated ? nil : self.session, k)
        }
        guard let session else { return false }
        let props: CFDictionary? = key ? [kVTEncodeFrameOptionKey_ForceKeyFrame: true] as CFDictionary : nil
        let pts = CMTime(value: CMTimeValue(captureTimeMicros), timescale: 1_000_000)
        let t0 = Clock.nowNanos()
        let codec = settings.codec
        let is444 = chroma444
        let status = VTCompressionSessionEncodeFrame(session, imageBuffer: pixelBuffer, presentationTimeStamp: pts, duration: .invalid,
                                                     frameProperties: props, infoFlagsOut: nil) { [weak self] status, flags, sampleBuffer in
            guard let self else { return }
            guard status == noErr, let sampleBuffer, !flags.contains(.frameDropped) else {
                // The frame the keyframe request rode on never came out; ask again.
                if key { self.requestKeyframe() }
                return
            }
            guard let (payload, isKey) = VideoEncoder.makePayload(sampleBuffer, codec: codec, chroma444: is444, captureTimeMicros: captureTimeMicros) else { return }
            let ms = Double(Clock.nowNanos() - t0) / 1e6
            self.onEncoded?(EncodedFrame(payload: payload, keyframe: isKey, captureTimeMicros: captureTimeMicros, encodeMillis: ms))
        }
        if status != noErr, key { requestKeyframe() }
        return status == noErr
    }

    public func invalidate() {
        let s: VTCompressionSession? = lock.withLock {
            invalidated = true
            let s = session
            session = nil
            return s
        }
        if let s { VTCompressionSessionInvalidate(s) }
    }

    private static func makePayload(_ sbuf: CMSampleBuffer, codec: VideoCodec, chroma444: Bool, captureTimeMicros: UInt64) -> (Data, Bool)? {
        guard let block = CMSampleBufferGetDataBuffer(sbuf), let format = CMSampleBufferGetFormatDescription(sbuf) else { return nil }
        var notSync = false
        if let attachments = CMSampleBufferGetSampleAttachmentsArray(sbuf, createIfNecessary: false) as? [[CFString: Any]], let first = attachments.first {
            notSync = first[kCMSampleAttachmentKey_NotSync] as? Bool ?? false
        }
        let keyframe = !notSync
        let length = CMBlockBufferGetDataLength(block)
        let dims = CMVideoFormatDescriptionGetDimensions(format)

        var w = ByteWriter(capacity: length + 256)
        var flags: UInt8 = 0
        if keyframe { flags |= FrameHeader.flagKeyframe }
        if codec == .hevc { flags |= FrameHeader.flagHEVC }
        if chroma444 { flags |= FrameHeader.flag444 }
        w.u8(flags)
        w.u64(captureTimeMicros)
        w.u16(UInt16(clamping: Int(dims.width)))
        w.u16(UInt16(clamping: Int(dims.height)))
        if keyframe {
            let sets = parameterSets(of: format, codec: codec)
            guard !sets.isEmpty else { return nil }
            w.u8(UInt8(sets.count))
            for s in sets {
                w.u16(UInt16(s.count))
                w.raw(s)
            }
        }
        var out = w.data
        let headerLength = out.count
        out.count = headerLength + length
        let status = out.withUnsafeMutableBytes { raw -> OSStatus in
            CMBlockBufferCopyDataBytes(block, atOffset: 0, dataLength: length, destination: raw.baseAddress!.advanced(by: headerLength))
        }
        guard status == kCMBlockBufferNoErr else { return nil }
        return (out, keyframe)
    }

    private static func parameterSets(of format: CMFormatDescription, codec: VideoCodec) -> [Data] {
        var sets: [Data] = []
        var count = 0
        var index = 0
        repeat {
            var pointer: UnsafePointer<UInt8>?
            var size = 0
            let status: OSStatus
            if codec == .hevc {
                status = CMVideoFormatDescriptionGetHEVCParameterSetAtIndex(format, parameterSetIndex: index, parameterSetPointerOut: &pointer,
                                                                            parameterSetSizeOut: &size, parameterSetCountOut: &count, nalUnitHeaderLengthOut: nil)
            } else {
                status = CMVideoFormatDescriptionGetH264ParameterSetAtIndex(format, parameterSetIndex: index, parameterSetPointerOut: &pointer,
                                                                            parameterSetSizeOut: &size, parameterSetCountOut: &count, nalUnitHeaderLengthOut: nil)
            }
            guard status == noErr, let pointer else { return [] }
            sets.append(Data(bytes: pointer, count: size))
            index += 1
        } while index < count
        return sets
    }
}

public struct DecodedFrame {
    public let pixelBuffer: CVPixelBuffer
    public let captureTimeMicros: UInt64
    public let width: Int
    public let height: Int
    public let decodeMillis: Double
}

/// Hardware video decoder for the frames produced by `VideoEncoder`.
public final class VideoDecoder {
    private var session: VTDecompressionSession?
    private var format: CMVideoFormatDescription?
    private let outputPixelFormat: OSType?

    /// Called on a VideoToolbox thread, in decode order.
    public var onDecoded: ((DecodedFrame) -> Void)?
    /// The stream can't be decoded from here; a keyframe is needed.
    public var onFailure: (() -> Void)?

    /// `outputPixelFormat` nil keeps the decoder's native format (best for display).
    public init(outputPixelFormat: OSType? = nil) {
        self.outputPixelFormat = outputPixelFormat
    }

    deinit { invalidate() }

    public func invalidate() {
        if let session {
            VTDecompressionSessionInvalidate(session)
        }
        session = nil
        format = nil
    }

    /// Call from a single queue, in frame order.
    public func decode(_ payload: Data) {
        var r = ByteReader(payload)
        guard let flags = try? r.u8(), let captureTime = try? r.u64(), let width = try? r.u16(), let height = try? r.u16() else {
            onFailure?()
            return
        }
        let keyframe = flags & FrameHeader.flagKeyframe != 0
        let codec: VideoCodec = flags & FrameHeader.flagHEVC != 0 ? .hevc : .h264
        if keyframe {
            guard let count = try? r.u8(), count > 0 else {
                onFailure?()
                return
            }
            var sets: [Data] = []
            for _ in 0..<count {
                guard let len = try? r.u16(), let d = try? r.raw(Int(len)) else {
                    onFailure?()
                    return
                }
                sets.append(d)
            }
            guard let fd = VideoDecoder.makeFormat(sets, codec: codec) else {
                onFailure?()
                return
            }
            if session == nil || format == nil || !VTDecompressionSessionCanAcceptFormatDescription(session!, formatDescription: fd) {
                guard createSession(fd) else {
                    onFailure?()
                    return
                }
            }
            format = fd
        }
        guard let session, let format else {
            onFailure?() // delta frame before any keyframe
            return
        }
        let nal = r.rest()
        guard !nal.isEmpty, let sample = VideoDecoder.makeSampleBuffer(nal, format: format, ptsMicros: captureTime) else {
            onFailure?()
            return
        }
        let t0 = Clock.nowNanos()
        let w = Int(width), h = Int(height)
        let status = VTDecompressionSessionDecodeFrame(session, sampleBuffer: sample, flags: [._EnableAsynchronousDecompression],
                                                       infoFlagsOut: nil) { [weak self] status, _, imageBuffer, _, _ in
            guard let self else { return }
            guard status == noErr, let imageBuffer else {
                self.onFailure?()
                return
            }
            self.onDecoded?(DecodedFrame(pixelBuffer: imageBuffer, captureTimeMicros: captureTime, width: w, height: h,
                                         decodeMillis: Double(Clock.nowNanos() - t0) / 1e6))
        }
        if status != noErr {
            // Typically kVTInvalidSessionErr after sleep/GPU reset: rebuild on the next keyframe.
            invalidate()
            onFailure?()
        }
    }

    private func createSession(_ fd: CMVideoFormatDescription) -> Bool {
        if let session { VTDecompressionSessionInvalidate(session) }
        session = nil
        var attrs: [CFString: Any] = [
            kCVPixelBufferIOSurfacePropertiesKey: [:] as CFDictionary,
            kCVPixelBufferMetalCompatibilityKey: true,
        ]
        if let outputPixelFormat { attrs[kCVPixelBufferPixelFormatTypeKey] = outputPixelFormat }
        let spec: [CFString: Any] = [kVTVideoDecoderSpecification_EnableHardwareAcceleratedVideoDecoder: true]
        var s: VTDecompressionSession?
        let status = VTDecompressionSessionCreate(allocator: nil, formatDescription: fd, decoderSpecification: spec as CFDictionary,
                                                  imageBufferAttributes: attrs as CFDictionary, outputCallback: nil, decompressionSessionOut: &s)
        guard status == noErr, let s else {
            Log.error("decoder session creation failed: \(status)")
            return false
        }
        VTSessionSetProperty(s, key: kVTDecompressionPropertyKey_RealTime, value: kCFBooleanTrue)
        session = s
        return true
    }

    private static func makeFormat(_ sets: [Data], codec: VideoCodec) -> CMVideoFormatDescription? {
        // The CoreMedia calls want an array of base pointers that all stay valid for the call.
        let total = sets.reduce(0) { $0 + $1.count }
        let storage = UnsafeMutablePointer<UInt8>.allocate(capacity: max(total, 1))
        defer { storage.deallocate() }
        var pointers: [UnsafePointer<UInt8>] = []
        var sizes: [Int] = []
        var offset = 0
        for s in sets {
            s.copyBytes(to: storage.advanced(by: offset), count: s.count)
            pointers.append(UnsafePointer(storage.advanced(by: offset)))
            sizes.append(s.count)
            offset += s.count
        }
        var fd: CMFormatDescription?
        let status: OSStatus
        if codec == .hevc {
            status = CMVideoFormatDescriptionCreateFromHEVCParameterSets(allocator: nil, parameterSetCount: sets.count, parameterSetPointers: pointers,
                                                                         parameterSetSizes: sizes, nalUnitHeaderLength: 4, extensions: nil, formatDescriptionOut: &fd)
        } else {
            status = CMVideoFormatDescriptionCreateFromH264ParameterSets(allocator: nil, parameterSetCount: sets.count, parameterSetPointers: pointers,
                                                                         parameterSetSizes: sizes, nalUnitHeaderLength: 4, formatDescriptionOut: &fd)
        }
        return status == noErr ? fd : nil
    }

    private static func makeSampleBuffer(_ nal: Data, format: CMVideoFormatDescription, ptsMicros: UInt64) -> CMSampleBuffer? {
        var block: CMBlockBuffer?
        guard CMBlockBufferCreateWithMemoryBlock(allocator: nil, memoryBlock: nil, blockLength: nal.count, blockAllocator: nil, customBlockSource: nil,
                                                 offsetToData: 0, dataLength: nal.count, flags: 0, blockBufferOut: &block) == kCMBlockBufferNoErr,
            let block else { return nil }
        let copied = nal.withUnsafeBytes { raw in
            CMBlockBufferReplaceDataBytes(with: raw.baseAddress!, blockBuffer: block, offsetIntoDestination: 0, dataLength: nal.count)
        }
        guard copied == kCMBlockBufferNoErr else { return nil }
        var timing = CMSampleTimingInfo(duration: .invalid, presentationTimeStamp: CMTime(value: CMTimeValue(ptsMicros), timescale: 1_000_000), decodeTimeStamp: .invalid)
        var size = nal.count
        var sample: CMSampleBuffer?
        let status = CMSampleBufferCreateReady(allocator: nil, dataBuffer: block, formatDescription: format, sampleCount: 1, sampleTimingEntryCount: 1,
                                               sampleTimingArray: &timing, sampleSizeEntryCount: 1, sampleSizeArray: &size, sampleBufferOut: &sample)
        return status == noErr ? sample : nil
    }
}
