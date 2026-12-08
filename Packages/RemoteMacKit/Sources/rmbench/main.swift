// rmbench — headless end-to-end benchmark of the streaming pipeline.
//
// Renders a synthetic scrolling "desktop", pushes it through the real encoder, encrypted
// transport (in-memory link with optional loss, or real UDP on loopback) and decoder, and
// reports capture→decoded latency. Needs no screen-recording permission.
//
//   swift run -c release rmbench --width 2560 --height 1440 --fps 60 --seconds 10 --loss 0.02 --udp
//
// Run it for at least 10 seconds: an encoder that slows down a few seconds into a session (see the
// real-time note in VideoCodec.swift) looks fine in a shorter run. `--no-decode` leaves the decoder out,
// which is what the host's encoder sees when the viewer is another Mac (the two share hardware here).

import CoreGraphics
import CoreMedia
import CoreText
import CoreVideo
import Foundation
import Network
import RemoteMacKit
import VideoToolbox

struct Options {
    var width = 2560
    var height = 1440
    var fps = 60
    var seconds = 5.0
    var loss = 0.0
    var delay = 0.0
    var jitter = 0.0
    var udp = false
    var chroma444 = false
    var bitrate = 30_000_000
    var codec = VideoCodec.hevc
    var mode = "scroll"
    var decode = true
}

func parseOptions() -> Options {
    var o = Options()
    var it = CommandLine.arguments.dropFirst().makeIterator()
    while let a = it.next() {
        switch a {
        case "--width": o.width = Int(it.next() ?? "") ?? o.width
        case "--height": o.height = Int(it.next() ?? "") ?? o.height
        case "--fps": o.fps = Int(it.next() ?? "") ?? o.fps
        case "--seconds": o.seconds = Double(it.next() ?? "") ?? o.seconds
        case "--loss": o.loss = Double(it.next() ?? "") ?? o.loss
        case "--delay": o.delay = (Double(it.next() ?? "") ?? 0) / 1000
        case "--jitter": o.jitter = (Double(it.next() ?? "") ?? 0) / 1000
        case "--bitrate": o.bitrate = (Int(it.next() ?? "") ?? 30) * 1_000_000
        case "--udp": o.udp = true
        case "--444": o.chroma444 = true
        case "--h264": o.codec = .h264
        case "--mode": o.mode = it.next() ?? o.mode
        case "--no-decode": o.decode = false
        default:
            print("unknown option \(a)")
            exit(2)
        }
    }
    return o
}

/// A page of coloured monospace text, scrolled by `scroll` pixels: similar statistics to real UI.
func renderDesktop(width: Int, height: Int, scroll: Int, caret: Bool) -> CVPixelBuffer {
    var pb: CVPixelBuffer?
    let attrs: [CFString: Any] = [kCVPixelBufferIOSurfacePropertiesKey: [:] as CFDictionary, kCVPixelBufferCGBitmapContextCompatibilityKey: true]
    CVPixelBufferCreate(nil, width, height, kCVPixelFormatType_32BGRA, attrs as CFDictionary, &pb)
    let buffer = pb!
    CVPixelBufferLockBaseAddress(buffer, [])
    defer { CVPixelBufferUnlockBaseAddress(buffer, []) }
    let ctx = CGContext(data: CVPixelBufferGetBaseAddress(buffer), width: width, height: height, bitsPerComponent: 8,
                        bytesPerRow: CVPixelBufferGetBytesPerRow(buffer), space: CGColorSpace(name: CGColorSpace.sRGB)!,
                        bitmapInfo: CGImageAlphaInfo.premultipliedFirst.rawValue | CGBitmapInfo.byteOrder32Little.rawValue)!
    ctx.setFillColor(CGColor(red: 1, green: 1, blue: 1, alpha: 1))
    ctx.fill(CGRect(x: 0, y: 0, width: width, height: height))
    let font = CTFontCreateWithName("Menlo" as CFString, 26, nil)
    let colors = [CGColor(red: 0.1, green: 0.1, blue: 0.1, alpha: 1), CGColor(red: 0.8, green: 0.1, blue: 0.1, alpha: 1),
                  CGColor(red: 0.1, green: 0.3, blue: 0.9, alpha: 1), CGColor(red: 0.1, green: 0.6, blue: 0.2, alpha: 1)]
    var line = 0
    var y = height + (scroll % 34)
    while y > -40 {
        let n = line + scroll / 34
        let text = "func example\(n)(_ value: Int) -> String { return \"The quick brown fox jumps over the lazy dog \\(value)\" } // comment \(line)"
        let attributed = NSAttributedString(string: text, attributes: [
            NSAttributedString.Key(kCTFontAttributeName as String): font,
            NSAttributedString.Key(kCTForegroundColorAttributeName as String): colors[n % colors.count],
        ])
        ctx.textPosition = CGPoint(x: 40, y: y)
        CTLineDraw(CTLineCreateWithAttributedString(attributed), ctx)
        y -= 34
        line += 1
    }
    if caret {
        ctx.setFillColor(colors[0])
        ctx.fill(CGRect(x: 600, y: height / 2, width: 3, height: 30))
    }
    return buffer
}

func convert(_ source: CVPixelBuffer, to format: OSType) -> CVPixelBuffer {
    var out: CVPixelBuffer?
    CVPixelBufferCreate(nil, CVPixelBufferGetWidth(source), CVPixelBufferGetHeight(source), format,
                        [kCVPixelBufferIOSurfacePropertiesKey: [:] as CFDictionary] as CFDictionary, &out)
    var session: VTPixelTransferSession?
    VTPixelTransferSessionCreate(allocator: nil, pixelTransferSessionOut: &session)
    VTPixelTransferSessionTransferImage(session!, from: source, to: out!)
    // Tagged the way ScreenCaptureKit tags its frames. The encoder is told the stream is BT.709; a frame
    // that says anything else (or nothing) gets converted first, which costs milliseconds the app never pays.
    CVBufferSetAttachment(out!, kCVImageBufferColorPrimariesKey, kCVImageBufferColorPrimaries_ITU_R_709_2, .shouldPropagate)
    CVBufferSetAttachment(out!, kCVImageBufferTransferFunctionKey, kCVImageBufferTransferFunction_ITU_R_709_2, .shouldPropagate)
    CVBufferSetAttachment(out!, kCVImageBufferYCbCrMatrixKey, kCVImageBufferYCbCrMatrix_ITU_R_709_2, .shouldPropagate)
    return out!
}

func percentile(_ values: [Double], _ p: Double) -> Double {
    guard !values.isEmpty else { return 0 }
    let s = values.sorted()
    return s[min(s.count - 1, Int(Double(s.count) * p))]
}

let options = parseOptions()
let keys = (SessionKeys.derive(accessKey: "BENCH-BENCH-BENCH-BENCH", clientNonce: Data(count: 16), hostNonce: Data(count: 16), role: .host),
            SessionKeys.derive(accessKey: "BENCH-BENCH-BENCH-BENCH", clientNonce: Data(count: 16), hostNonce: Data(count: 16), role: .client))
let hostQueue = DispatchQueue(label: "bench.host", qos: .userInteractive)
let viewerQueue = DispatchQueue(label: "bench.viewer", qos: .userInteractive)

var hostLink: DatagramLink
var viewerLink: DatagramLink
var loopback: (a: LoopbackLink, b: LoopbackLink)?

if options.udp {
    // Real UDP sockets on loopback, through Network.framework, exactly like a session.
    let listener = try NWListener(using: UDPLink.parameters(), on: .any)
    let ready = DispatchSemaphore(value: 0)
    var accepted: NWConnection?
    listener.newConnectionHandler = { c in
        accepted = c
        ready.signal()
    }
    let listening = DispatchSemaphore(value: 0)
    listener.stateUpdateHandler = { if case .ready = $0 { listening.signal() } }
    listener.start(queue: hostQueue)
    listening.wait()
    let out = NWConnection(host: "127.0.0.1", port: listener.port!, using: UDPLink.parameters())
    let v = UDPLink(connection: out, queue: viewerQueue)
    v.start()
    v.send([Data([0])]) // first datagram makes the listener produce its connection
    ready.wait()
    let h = UDPLink(connection: accepted!, queue: hostQueue)
    h.start()
    hostLink = h
    viewerLink = v
    if options.loss > 0 { print("note: --loss is only simulated on the in-memory link (omit --udp)") }
} else {
    let pair = LoopbackLink.pair(queueA: hostQueue, queueB: viewerQueue,
                                 impairment: .init(lossRate: options.loss, delay: options.delay, jitter: options.jitter))
    loopback = pair
    hostLink = pair.a
    viewerLink = pair.b
}

let host = MediaTransport(link: hostLink, keys: keys.0, queue: hostQueue)
let viewer = MediaTransport(link: viewerLink, keys: keys.1, queue: viewerQueue)

let encoder = try VideoEncoder(settings: EncoderSettings(width: options.width, height: options.height, fps: options.fps, bitrate: options.bitrate,
                                                         codec: options.codec, chroma444: options.chroma444))
let decoder = VideoDecoder()

let lock = NSLock()
var totalLatency: [Double] = []
var encodeMs: [Double] = []
var decodeMs: [Double] = []
var networkMs: [Double] = []
var decoded = 0
var decodeFailures = 0
var keyframeRequests = 0
var bytes = 0
var keyframes = 0

encoder.onEncoded = { frame in
    lock.lock()
    encodeMs.append(frame.encodeMillis)
    bytes += frame.payload.count
    if frame.keyframe { keyframes += 1 }
    sentAt[frame.captureTimeMicros] = Clock.nowMicros()
    lock.unlock()
    host.sendVideoFrame(frame.payload, keyframe: frame.keyframe)
}
var sentAt: [UInt64: UInt64] = [:] // capture time → when the encoder handed the frame over
viewer.onVideoFrame = { frame in
    let now = Clock.nowMicros()
    if let capture = VideoFrameInfo.captureTimeMicros(of: frame.data) {
        lock.lock()
        if let sent = sentAt.removeValue(forKey: capture) { networkMs.append(Double(now - sent) / 1000) }
        if !options.decode {
            decoded += 1
            totalLatency.append(Double(now - capture) / 1000)
        }
        lock.unlock()
    }
    if options.decode { decoder.decode(frame.data) }
}
viewer.onNeedKeyframe = {
    lock.lock()
    keyframeRequests += 1
    lock.unlock()
    encoder.requestKeyframe()
}
decoder.onDecoded = { frame in
    let now = Clock.nowMicros()
    lock.lock()
    decoded += 1
    totalLatency.append(Double(now - frame.captureTimeMicros) / 1000)
    decodeMs.append(frame.decodeMillis)
    lock.unlock()
}
decoder.onFailure = {
    lock.lock()
    decodeFailures += 1
    lock.unlock()
    viewer.resyncIncomingVideo()
    encoder.requestKeyframe()
}

host.start()
viewer.start()

let sourceFormat: OSType = encoder.chroma444 ? kCVPixelFormatType_444YpCbCr8BiPlanarVideoRange : kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
print("rendering source frames…")
let sourceFrames: [CVPixelBuffer] = (0..<24).map { i in
    convert(renderDesktop(width: options.width, height: options.height, scroll: options.mode == "scroll" ? i * 23 : 0, caret: i % 2 == 0), to: sourceFormat)
}

let total = Int(options.seconds * Double(options.fps))
print("streaming \(options.width)x\(options.height) @\(options.fps) for \(options.seconds)s  codec=\(options.codec) 4:4:4=\(encoder.chroma444) " +
      "link=\(options.udp ? "udp-loopback" : "memory") loss=\(options.loss * 100)% delay=\(options.delay * 1000)ms jitter=\(options.jitter * 1000)ms")
let interval = 1.0 / Double(options.fps)
let start = Clock.now()
var submitted = 0
for i in 0..<total {
    let due = start + Double(i) * interval
    let wait = due - Clock.now()
    if wait > 0 { usleep(UInt32(wait * 1e6)) }
    if encoder.encode(sourceFrames[i % sourceFrames.count], captureTimeMicros: Clock.nowMicros()) { submitted += 1 }
}
usleep(400_000)
let elapsed = Clock.now() - start - 0.4

lock.lock()
let skip = min(totalLatency.count / 10, 30) // ignore encoder warm-up
let lat = Array(totalLatency.dropFirst(skip))
print(String(format: "frames: submitted=%d decoded=%d (%.1f fps)  keyframes=%d  keyframe requests=%d  decode failures=%d",
             submitted, decoded, Double(decoded) / elapsed, keyframes, keyframeRequests, decodeFailures))
print(String(format: "bitrate: %.1f Mbps", Double(bytes) * 8 / elapsed / 1e6))
print(String(format: "capture→%@ latency ms: p50=%.1f p95=%.1f p99=%.1f max=%.1f", options.decode ? "decoded" : "received", percentile(lat, 0.5), percentile(lat, 0.95), percentile(lat, 0.99), lat.max() ?? 0))
print(String(format: "  encode ms: p50=%.1f p95=%.1f   network ms: p50=%.1f p95=%.1f   decode ms: p50=%.1f p95=%.1f", percentile(encodeMs, 0.5), percentile(encodeMs, 0.95),
             percentile(networkMs, 0.5), percentile(networkMs, 0.95), percentile(decodeMs, 0.5), percentile(decodeMs, 0.95)))
// The encoder must be as quick late in a session as at its start.
let tail = Array(encodeMs.suffix(max(1, encodeMs.count / 4))), head = Array(encodeMs.dropFirst(min(30, encodeMs.count / 10)).prefix(max(1, encodeMs.count / 4)))
print(String(format: "  encode ms, first quarter vs last: p50 %.1f → %.1f", percentile(head, 0.5), percentile(tail, 0.5)))
lock.unlock()
let hs = host.stats, vs = viewer.stats
print("transport: sent \(hs.bytesSent / 1024) KiB, retransmitted packets=\(hs.retransmittedPackets), receiver nacked=\(vs.receive.packetsNacked) " +
      "dups=\(vs.receive.duplicatePackets) skipped frames=\(vs.receive.framesSkipped) rtt=\(String(format: "%.2f", viewer.rtt * 1000))ms")
if let loopback { print("link: \(loopback.a.sent) datagrams host→viewer, \(loopback.a.dropped) dropped") }
exit(decoded > 0 ? 0 : 1)
