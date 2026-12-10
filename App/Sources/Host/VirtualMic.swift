import AppKit
import AudioToolbox
import CoreAudio
import Foundation
import RemoteMacKit

/// Core Audio helpers for the virtual microphone driver (see native/AudioDriver/RemoteMacAudio.c).
enum VirtualMic {
    static let microphoneUID = "RemoteMacMicrophone_UID"
    static let feedUID = "RemoteMacMicFeed_UID"
    static let driverName = "RemoteMacAudio.driver"
    static let installDirectory = "/Library/Audio/Plug-Ins/HAL"

    static func device(uid: String) -> AudioDeviceID? {
        var address = AudioObjectPropertyAddress(mSelector: kAudioHardwarePropertyTranslateUIDToDevice, mScope: kAudioObjectPropertyScopeGlobal,
                                                 mElement: kAudioObjectPropertyElementMain)
        var cfUID = uid as CFString
        var id = AudioDeviceID(kAudioObjectUnknown)
        var size = UInt32(MemoryLayout<AudioDeviceID>.size)
        let status = withUnsafePointer(to: &cfUID) { qualifier in
            AudioObjectGetPropertyData(AudioObjectID(kAudioObjectSystemObject), &address, UInt32(MemoryLayout<CFString>.size), qualifier, &size, &id)
        }
        return status == noErr && id != kAudioObjectUnknown ? id : nil
    }

    /// The driver is loaded and its devices exist.
    static var isAvailable: Bool { device(uid: feedUID) != nil && device(uid: microphoneUID) != nil }

    static var isInstalledOnDisk: Bool { FileManager.default.fileExists(atPath: installDirectory + "/" + driverName) }

    static var bundledDriverURL: URL? {
        let url = Bundle.main.resourceURL?.appendingPathComponent(driverName)
        return url.flatMap { FileManager.default.fileExists(atPath: $0.path) ? $0 : nil }
    }

    /// True while some app on this Mac is recording from the RemoteMac Microphone.
    static var isInUse: Bool {
        guard let mic = device(uid: microphoneUID) else { return false }
        var address = AudioObjectPropertyAddress(mSelector: kAudioDevicePropertyDeviceIsRunningSomewhere, mScope: kAudioObjectPropertyScopeGlobal,
                                                 mElement: kAudioObjectPropertyElementMain)
        var running: UInt32 = 0
        var size = UInt32(MemoryLayout<UInt32>.size)
        guard AudioObjectGetPropertyData(mic, &address, 0, nil, &size, &running) == noErr else { return false }
        return running != 0
    }

    /// Copies the driver into /Library and restarts coreaudiod. Asks for an administrator password.
    /// Returns nil on success or a message describing the failure.
    static func install() -> String? {
        guard let source = bundledDriverURL else { return "This build doesn't include the audio driver." }
        let destination = installDirectory + "/" + driverName
        return runPrivileged("""
        /bin/mkdir -p \(quote(installDirectory)) && /bin/rm -rf \(quote(destination)) && /bin/cp -R \(quote(source.path)) \(quote(destination)) && \
        /usr/sbin/chown -R root:wheel \(quote(destination)) && /usr/bin/killall coreaudiod
        """)
    }

    static func uninstall() -> String? {
        runPrivileged("/bin/rm -rf \(quote(installDirectory + "/" + driverName)) && /usr/bin/killall coreaudiod")
    }

    private static func quote(_ s: String) -> String { "'" + s.replacingOccurrences(of: "'", with: "'\\''") + "'" }

    private static func runPrivileged(_ shell: String) -> String? {
        let escaped = shell.replacingOccurrences(of: "\\", with: "\\\\").replacingOccurrences(of: "\"", with: "\\\"")
        let script = NSAppleScript(source: "do shell script \"\(escaped)\" with administrator privileges")
        var error: NSDictionary?
        script?.executeAndReturnError(&error)
        if let error {
            if (error[NSAppleScript.errorNumber] as? Int) == -128 { return "Cancelled." }
            return error[NSAppleScript.errorMessage] as? String ?? "Installation failed."
        }
        return nil
    }
}

/// Mutes this Mac's speakers for the duration of a session (the audio is still captured and
/// sent to the viewer), and puts things back afterwards.
final class SpeakerMuter {
    private var device: AudioDeviceID = 0
    private var previous: UInt32?

    private func muteAddress() -> AudioObjectPropertyAddress {
        AudioObjectPropertyAddress(mSelector: kAudioDevicePropertyMute, mScope: kAudioDevicePropertyScopeOutput, mElement: kAudioObjectPropertyElementMain)
    }

    func mute() {
        guard previous == nil else { return }
        var address = AudioObjectPropertyAddress(mSelector: kAudioHardwarePropertyDefaultOutputDevice, mScope: kAudioObjectPropertyScopeGlobal,
                                                 mElement: kAudioObjectPropertyElementMain)
        var id = AudioDeviceID(0)
        var size = UInt32(MemoryLayout<AudioDeviceID>.size)
        guard AudioObjectGetPropertyData(AudioObjectID(kAudioObjectSystemObject), &address, 0, nil, &size, &id) == noErr, id != 0 else { return }
        var mute = muteAddress()
        guard AudioObjectHasProperty(id, &mute) else { return }
        var current: UInt32 = 0
        size = UInt32(MemoryLayout<UInt32>.size)
        guard AudioObjectGetPropertyData(id, &mute, 0, nil, &size, &current) == noErr else { return }
        var on: UInt32 = 1
        guard AudioObjectSetPropertyData(id, &mute, 0, nil, size, &on) == noErr else { return }
        device = id
        previous = current
    }

    func restore() {
        guard var value = previous else { return }
        previous = nil
        var mute = muteAddress()
        AudioObjectSetPropertyData(device, &mute, 0, nil, UInt32(MemoryLayout<UInt32>.size), &value)
    }
}

/// Plays a mono jitter buffer into a specific Core Audio device through an output AudioUnit.
/// On the host this is how the viewer's microphone reaches the hidden "Mic Feed" device.
final class AudioDeviceOutput {
    private var unit: AudioUnit?
    private let source: AudioJitterBuffer
    private let scratch: UnsafeMutablePointer<Float>
    private let scratchFrames = 8192
    private(set) var running = false

    init(source: AudioJitterBuffer) {
        precondition(source.channels == 1)
        self.source = source
        scratch = .allocate(capacity: scratchFrames)
    }

    deinit {
        stop()
        scratch.deallocate()
    }

    func start(deviceID: AudioDeviceID) -> Bool {
        stop()
        var description = AudioComponentDescription(componentType: kAudioUnitType_Output, componentSubType: kAudioUnitSubType_HALOutput,
                                                    componentManufacturer: kAudioUnitManufacturer_Apple, componentFlags: 0, componentFlagsMask: 0)
        guard let component = AudioComponentFindNext(nil, &description) else { return false }
        var instance: AudioUnit?
        guard AudioComponentInstanceNew(component, &instance) == noErr, let unit = instance else { return false }

        var device = deviceID
        var status = AudioUnitSetProperty(unit, kAudioOutputUnitProperty_CurrentDevice, kAudioUnitScope_Global, 0, &device, UInt32(MemoryLayout<AudioDeviceID>.size))
        // A small IO buffer keeps the added microphone latency to a few milliseconds.
        var frames: UInt32 = 256
        var bufferAddress = AudioObjectPropertyAddress(mSelector: kAudioDevicePropertyBufferFrameSize, mScope: kAudioObjectPropertyScopeGlobal,
                                                       mElement: kAudioObjectPropertyElementMain)
        AudioObjectSetPropertyData(deviceID, &bufferAddress, 0, nil, UInt32(MemoryLayout<UInt32>.size), &frames)

        var format = AudioStreamBasicDescription(mSampleRate: AudioWire.sampleRate, mFormatID: kAudioFormatLinearPCM,
                                                 mFormatFlags: kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked | kAudioFormatFlagsNativeEndian,
                                                 mBytesPerPacket: 8, mFramesPerPacket: 1, mBytesPerFrame: 8, mChannelsPerFrame: 2, mBitsPerChannel: 32, mReserved: 0)
        if status == noErr {
            status = AudioUnitSetProperty(unit, kAudioUnitProperty_StreamFormat, kAudioUnitScope_Input, 0, &format, UInt32(MemoryLayout<AudioStreamBasicDescription>.size))
        }
        var callback = AURenderCallbackStruct(inputProc: { refCon, _, _, _, frameCount, ioData in
            let me = Unmanaged<AudioDeviceOutput>.fromOpaque(refCon).takeUnretainedValue()
            guard let ioData, let out = ioData.pointee.mBuffers.mData?.assumingMemoryBound(to: Float.self) else { return noErr }
            let n = min(Int(frameCount), me.scratchFrames)
            me.source.pull(into: me.scratch, frames: n)
            for i in 0..<n {
                let v = me.scratch[i]
                out[i * 2] = v
                out[i * 2 + 1] = v
            }
            if n < Int(frameCount) { memset(out + n * 2, 0, (Int(frameCount) - n) * 8) }
            return noErr
        }, inputProcRefCon: Unmanaged.passUnretained(self).toOpaque())
        if status == noErr {
            status = AudioUnitSetProperty(unit, kAudioUnitProperty_SetRenderCallback, kAudioUnitScope_Input, 0, &callback, UInt32(MemoryLayout<AURenderCallbackStruct>.size))
        }
        if status == noErr { status = AudioUnitInitialize(unit) }
        if status == noErr { status = AudioOutputUnitStart(unit) }
        guard status == noErr else {
            Log.error("mic feed output failed to start: \(status)")
            AudioComponentInstanceDispose(unit)
            return false
        }
        self.unit = unit
        running = true
        return true
    }

    func stop() {
        guard let unit else { return }
        AudioOutputUnitStop(unit)
        AudioUnitUninitialize(unit)
        AudioComponentInstanceDispose(unit)
        self.unit = nil
        running = false
    }
}
