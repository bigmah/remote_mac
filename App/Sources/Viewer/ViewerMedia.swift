import AVFoundation
import CoreMedia
import Foundation
import RemoteMacKit

/// Small lock-protected FIFO of mono float samples, written from the audio IO thread and
/// drained by a packetising timer.
private final class FloatFIFO {
    private let capacity: Int
    private let storage: UnsafeMutablePointer<Float>
    private var read = 0
    private var count = 0
    private let lock = UnfairLock()

    init(capacity: Int) {
        self.capacity = capacity
        storage = .allocate(capacity: capacity)
    }

    deinit { storage.deallocate() }

    func write(_ samples: UnsafePointer<Float>, count n: Int) {
        lock.lock()
        defer { lock.unlock() }
        var w = (read + count) % capacity
        for i in 0..<n {
            if count == capacity { // overflow: drop the oldest
                read = (read + 1) % capacity
                count -= 1
            }
            storage[w] = samples[i]
            w += 1
            if w == capacity { w = 0 }
            count += 1
        }
    }

    func readAll(into out: inout [Float]) {
        lock.lock()
        defer { lock.unlock() }
        out.removeAll(keepingCapacity: true)
        var r = read
        for _ in 0..<count {
            out.append(storage[r])
            r += 1
            if r == capacity { r = 0 }
        }
        read = r
        count = 0
    }

    func clear() {
        lock.withLock {
            read = 0
            count = 0
        }
    }
}

/// The viewer's audio: plays the host's system audio and (when wanted) captures the local
/// microphone to send back.
///
/// Both run in one AVAudioEngine so that Apple's voice processing can cancel the host audio
/// coming out of the speakers from what the microphone picks up — otherwise people on a call
/// would hear themselves echoed back through this Mac.
final class ClientAudio {
    /// Host → viewer system audio (stereo).
    let playback = AudioJitterBuffer(channels: 2, targetMs: 35)
    /// (PCM packet, timestamp). Called on a background queue.
    var onMicPacket: ((Data, UInt32) -> Void)?
    /// Called on the main queue when the microphone actually starts / stops.
    var onMicStateChanged: ((Bool) -> Void)?

    private var engine = AVAudioEngine()
    private var sourceNode: AVAudioSourceNode?
    private var sinkNode: AVAudioSinkNode?
    private let scratch = UnsafeMutablePointer<Float>.allocate(capacity: 16384)
    private let micFIFO = FloatFIFO(capacity: 48_000)
    private let micPacketizer = PCMPacketizer(channels: 1)
    private var micTimer: DispatchSourceTimer?
    private var micConverter: AVAudioConverter?
    private var micInputRate: Double = 48_000
    private var drained: [Float] = []
    private let workQueue = DispatchQueue(label: "remotemac.viewer.audio", qos: .userInteractive)
    private var running = false
    private var micWanted = false
    private var echoCancellation = true
    private var observer: NSObjectProtocol?
    private(set) var micRunning = false
    var muted = false

    init() {
        micPacketizer.onPacket = { [weak self] data, ts in self?.onMicPacket?(data, ts) }
    }

    deinit {
        stop()
        scratch.deallocate()
    }

    func start() {
        workQueue.async { [self] in
            running = true
            rebuild()
        }
    }

    func stop() {
        workQueue.sync { [self] in
            running = false
            teardownEngine()
        }
    }

    /// Turn the microphone on or off. Rebuilds the engine because voice processing can only
    /// be switched while it is stopped.
    func setMicrophone(enabled: Bool, echoCancellation: Bool) {
        workQueue.async { [self] in
            guard enabled != micWanted || echoCancellation != self.echoCancellation else { return }
            micWanted = enabled
            self.echoCancellation = echoCancellation
            if running { rebuild() }
        }
    }

    private func teardownEngine() {
        if let observer { NotificationCenter.default.removeObserver(observer) }
        observer = nil
        micTimer?.cancel()
        micTimer = nil
        engine.stop()
        if micRunning {
            micRunning = false
            DispatchQueue.main.async { [weak self] in self?.onMicStateChanged?(false) }
        }
        micFIFO.clear()
        micPacketizer.reset()
    }

    private func rebuild() {
        teardownEngine()
        // A fresh engine each time: toggling voice processing on a used engine is unreliable.
        engine = AVAudioEngine()
        let format = AVAudioFormat(standardFormatWithSampleRate: AudioWire.sampleRate, channels: 2)!

        var wantMic = micWanted
        if wantMic, AVCaptureDevice.authorizationStatus(for: .audio) != .authorized { wantMic = false }

        if wantMic {
            do {
                // Must happen before the graph is built. With this on, the engine's output is the
                // reference signal the canceller subtracts from the microphone.
                try engine.inputNode.setVoiceProcessingEnabled(echoCancellation)
                if echoCancellation {
                    engine.inputNode.voiceProcessingOtherAudioDuckingConfiguration = .init(enableAdvancedDucking: false, duckingLevel: .min)
                }
            } catch {
                Log.error("voice processing unavailable: \(error.localizedDescription)")
            }
        }

        let source = AVAudioSourceNode(format: format) { [weak self] isSilence, _, frameCount, audioBufferList -> OSStatus in
            guard let self else { return noErr }
            let frames = min(Int(frameCount), 8192)
            let buffers = UnsafeMutableAudioBufferListPointer(audioBufferList)
            if self.muted {
                for b in buffers { memset(b.mData, 0, Int(b.mDataByteSize)) }
                isSilence.pointee = true
                return noErr
            }
            self.playback.pull(into: self.scratch, frames: frames)
            if buffers.count >= 2, let l = buffers[0].mData?.assumingMemoryBound(to: Float.self), let r = buffers[1].mData?.assumingMemoryBound(to: Float.self) {
                for i in 0..<frames {
                    l[i] = self.scratch[i * 2]
                    r[i] = self.scratch[i * 2 + 1]
                }
            } else if let m = buffers.first?.mData?.assumingMemoryBound(to: Float.self) {
                for i in 0..<frames { m[i] = (self.scratch[i * 2] + self.scratch[i * 2 + 1]) * 0.5 }
            }
            return noErr
        }
        sourceNode = source
        engine.attach(source)
        engine.connect(source, to: engine.mainMixerNode, format: format)
        // Connect the mixer to the output explicitly. With voice processing on, the connection the engine
        // would otherwise make by itself leaves the audio unit unable to initialise (start fails, -10875).
        let outputRate = engine.outputNode.outputFormat(forBus: 0).sampleRate
        if let outputFormat = AVAudioFormat(standardFormatWithSampleRate: outputRate > 0 ? outputRate : AudioWire.sampleRate, channels: 2) {
            engine.connect(engine.mainMixerNode, to: engine.outputNode, format: outputFormat)
        }

        var micStarted = false
        if wantMic {
            let inputFormat = engine.inputNode.outputFormat(forBus: 0)
            if inputFormat.sampleRate > 0, inputFormat.channelCount > 0 {
                micInputRate = inputFormat.sampleRate
                let sink = AVAudioSinkNode { [weak self] _, frameCount, audioBufferList -> OSStatus in
                    // Real-time thread: just copy the first channel out.
                    guard let self, let data = audioBufferList.pointee.mBuffers.mData else { return noErr }
                    self.micFIFO.write(data.assumingMemoryBound(to: Float.self), count: Int(frameCount))
                    return noErr
                }
                sinkNode = sink
                engine.attach(sink)
                engine.connect(engine.inputNode, to: sink, format: inputFormat)
                micConverter = nil
                if micInputRate != AudioWire.sampleRate,
                   let from = AVAudioFormat(standardFormatWithSampleRate: micInputRate, channels: 1),
                   let to = AVAudioFormat(standardFormatWithSampleRate: AudioWire.sampleRate, channels: 1) {
                    micConverter = AVAudioConverter(from: from, to: to)
                }
                micStarted = true
            }
        }

        engine.prepare()
        do {
            try engine.start()
        } catch {
            Log.error("audio engine failed to start: \(error.localizedDescription)")
            return
        }
        playback.reset()

        if micStarted {
            let timer = DispatchSource.makeTimerSource(flags: .strict, queue: workQueue)
            timer.schedule(deadline: .now(), repeating: .milliseconds(5), leeway: .milliseconds(1))
            timer.setEventHandler { [weak self] in self?.drainMicrophone() }
            timer.resume()
            micTimer = timer
            micRunning = true
            DispatchQueue.main.async { [weak self] in self?.onMicStateChanged?(true) }
        }

        // Headphones plugged in, AirPods connected, default device changed…
        observer = NotificationCenter.default.addObserver(forName: .AVAudioEngineConfigurationChange, object: engine, queue: nil) { [weak self] _ in
            self?.workQueue.asyncAfter(deadline: .now() + 0.3) {
                guard let self, self.running else { return }
                self.rebuild()
            }
        }
    }

    private func drainMicrophone() {
        micFIFO.readAll(into: &drained)
        guard !drained.isEmpty else { return }
        if let converter = micConverter {
            let inFormat = converter.inputFormat, outFormat = converter.outputFormat
            guard let input = AVAudioPCMBuffer(pcmFormat: inFormat, frameCapacity: AVAudioFrameCount(drained.count)) else { return }
            input.frameLength = AVAudioFrameCount(drained.count)
            drained.withUnsafeBufferPointer { src in
                input.floatChannelData![0].update(from: src.baseAddress!, count: drained.count)
            }
            let capacity = AVAudioFrameCount(Double(drained.count) * outFormat.sampleRate / inFormat.sampleRate) + 32
            guard let output = AVAudioPCMBuffer(pcmFormat: outFormat, frameCapacity: capacity) else { return }
            var consumed = false
            converter.convert(to: output, error: nil) { _, status in
                if consumed {
                    status.pointee = .noDataNow
                    return nil
                }
                consumed = true
                status.pointee = .haveData
                return input
            }
            if output.frameLength > 0 {
                micPacketizer.append(interleaved: output.floatChannelData![0], frames: Int(output.frameLength))
            }
        } else {
            drained.withUnsafeBufferPointer { micPacketizer.append(interleaved: $0.baseAddress!, frames: drained.count) }
        }
    }
}

/// Captures this Mac's camera for the host's virtual camera.
final class CameraCapturer: NSObject, AVCaptureVideoDataOutputSampleBufferDelegate {
    private let session = AVCaptureSession()
    private let queue = DispatchQueue(label: "remotemac.viewer.camera", qos: .userInitiated)
    private var configured = false
    /// (pixel buffer, capture time in micros). Called on the camera queue.
    var onFrame: ((CVPixelBuffer, UInt64) -> Void)?
    private(set) var running = false

    /// Real cameras only: never our own virtual camera (possible when one Mac runs both roles).
    static func availableDevices() -> [AVCaptureDevice] {
        var types: [AVCaptureDevice.DeviceType] = [.builtInWideAngleCamera]
        if #available(macOS 14.0, *) { types += [.external, .continuityCamera] }
        return AVCaptureDevice.DiscoverySession(deviceTypes: types, mediaType: .video, position: .unspecified).devices
            .filter { $0.uniqueID != VirtualCameraConstants.deviceUID && !$0.localizedName.hasPrefix("RemoteMac") }
    }

    func start(deviceID: String? = nil, completion: @escaping (Bool) -> Void) {
        queue.async { [self] in
            guard AVCaptureDevice.authorizationStatus(for: .video) == .authorized else { return completion(false) }
            if !configured {
                let devices = CameraCapturer.availableDevices()
                let chosen = devices.first { $0.uniqueID == deviceID }
                    ?? AVCaptureDevice.default(for: .video).flatMap { d in devices.first { $0.uniqueID == d.uniqueID } }
                    ?? devices.first
                guard let device = chosen, let input = try? AVCaptureDeviceInput(device: device) else { return completion(false) }
                session.beginConfiguration()
                if session.canSetSessionPreset(.hd1920x1080) {
                    session.sessionPreset = .hd1920x1080
                } else if session.canSetSessionPreset(.hd1280x720) {
                    session.sessionPreset = .hd1280x720
                }
                guard session.canAddInput(input) else {
                    session.commitConfiguration()
                    return completion(false)
                }
                session.addInput(input)
                let output = AVCaptureVideoDataOutput()
                output.videoSettings = [kCVPixelBufferPixelFormatTypeKey as String: kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange]
                output.alwaysDiscardsLateVideoFrames = true
                output.setSampleBufferDelegate(self, queue: queue)
                guard session.canAddOutput(output) else {
                    session.commitConfiguration()
                    return completion(false)
                }
                session.addOutput(output)
                session.commitConfiguration()
                configured = true
            }
            session.startRunning()
            running = session.isRunning
            completion(running)
        }
    }

    func stop() {
        queue.async { [self] in
            if session.isRunning { session.stopRunning() }
            running = false
        }
    }

    func captureOutput(_ output: AVCaptureOutput, didOutput sampleBuffer: CMSampleBuffer, from connection: AVCaptureConnection) {
        guard let buffer = sampleBuffer.imageBuffer else { return }
        onFrame?(buffer, Clock.nowMicros())
    }
}
