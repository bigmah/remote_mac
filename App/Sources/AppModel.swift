import AppKit
import AVFoundation
import Combine
import Foundation
import RemoteMacKit
import Security
import ServiceManagement

/// Generic-password keychain storage for access keys.
enum Keychain {
    static func get(service: String, account: String) -> String? {
        let query: [CFString: Any] = [kSecClass: kSecClassGenericPassword, kSecAttrService: service, kSecAttrAccount: account,
                                      kSecReturnData: true, kSecMatchLimit: kSecMatchLimitOne]
        var result: AnyObject?
        guard SecItemCopyMatching(query as CFDictionary, &result) == errSecSuccess, let data = result as? Data else { return nil }
        return String(data: data, encoding: .utf8)
    }

    static func set(_ value: String, service: String, account: String) {
        let base: [CFString: Any] = [kSecClass: kSecClassGenericPassword, kSecAttrService: service, kSecAttrAccount: account]
        SecItemDelete(base as CFDictionary)
        var add = base
        add[kSecValueData] = Data(value.utf8)
        add[kSecAttrAccessible] = kSecAttrAccessibleAfterFirstUnlock
        SecItemAdd(add as CFDictionary, nil)
    }

    static func delete(service: String, account: String) {
        SecItemDelete([kSecClass: kSecClassGenericPassword, kSecAttrService: service, kSecAttrAccount: account] as CFDictionary)
    }
}

/// The key that lets other Macs control this one.
///
/// Kept in a private file (owner-only) rather than the keychain: a host has to come up unattended —
/// at login, after an update — and a keychain permission prompt on a Mac nobody is sitting at would
/// lock its owner out.
enum HostKeyStore {
    static var url: URL {
        let base = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask).first
            ?? URL(fileURLWithPath: NSHomeDirectory()).appendingPathComponent("Library/Application Support")
        return base.appendingPathComponent("RemoteMac", isDirectory: true).appendingPathComponent("access-key")
    }

    static func load() -> String? {
        guard let text = try? String(contentsOf: url, encoding: .utf8) else { return nil }
        let key = text.trimmingCharacters(in: .whitespacesAndNewlines)
        return AccessKey.isValid(key) ? AccessKey.format(key) : nil
    }

    @discardableResult
    static func save(_ key: String) -> Bool {
        let dir = url.deletingLastPathComponent()
        try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700])
        let fd = open(url.path, O_WRONLY | O_CREAT | O_TRUNC | O_NOFOLLOW, 0o600)
        guard fd >= 0 else { return false }
        defer { close(fd) }
        fchmod(fd, 0o600) // in case the file already existed with wider permissions
        let bytes = Array((key + "\n").utf8)
        return write(fd, bytes, bytes.count) == bytes.count
    }
}

enum HostStatus: Equatable {
    case off
    case starting
    case listening(port: UInt16)
    case failed(String)
}

/// App-wide state shared by the main window, the menu bar item and viewer windows. Main thread only.
final class AppModel: ObservableObject {
    static let shared = AppModel()

    private static let savedKeyService = "com.remotemac.app.saved-hosts"
    private static let pictureDefaultsVersion = 3
    private let defaults = UserDefaults.standard

    // MARK: Hosting

    @Published var hostEnabled: Bool {
        didSet {
            guard hostEnabled != oldValue else { return }
            if persistHostChoice { defaults.set(hostEnabled, forKey: "hostEnabled") }
            hostEnabled ? startHosting() : stopHosting()
        }
    }
    private var persistHostChoice = true
    private var sleepGuard: NSObjectProtocol?
    @Published private(set) var hostStatus = HostStatus.off
    @Published private(set) var connectedClient: String?
    @Published private(set) var lastHostMessage: String?
    @Published private(set) var accessKey: String
    @Published var muteSpeakers: Bool {
        didSet {
            defaults.set(muteSpeakers, forKey: "muteSpeakers")
            if hostEnabled, muteSpeakers != oldValue, connectedClient == nil { startHosting() }
        }
    }
    @Published private(set) var hostStats: HostSessionStats?

    @Published private(set) var screenRecordingGranted = false
    @Published private(set) var accessibilityGranted = false
    @Published private(set) var cameraStatus = CameraExtensionInstaller.Status.unknown
    @Published private(set) var micDriverAvailable = false
    @Published private(set) var micDriverMessage: String?
    @Published private(set) var launchAtLogin = false

    // MARK: Viewing

    @Published private(set) var discovered: [DiscoveredHost] = []
    @Published private(set) var sessions: [ViewerSession] = []
    @Published var viewerSettings: ViewerSettings { didSet { saveViewerSettings() } }
    @Published var systemKeyMode: SystemKeyMode {
        didSet { defaults.set(systemKeyMode.rawValue, forKey: "systemKeyMode") }
    }
    @Published var showStats: Bool { didSet { defaults.set(showStats, forKey: "showStats") } }

    let hostName = Host.current().localizedName ?? "Mac"
    var port: UInt16 = RemoteMacService.defaultPort

    private let server = HostServer()
    private let browser = HostBrowser()
    private let cameraInstaller = CameraExtensionInstaller()
    private var statusTimer: Timer?
    private var windowControllers: [UUID: ViewerWindowController] = [:]
    private var keyOverride: String?
    private var sessionObservers: [UUID: AnyCancellable] = [:]

    private init() {
        hostEnabled = defaults.bool(forKey: "hostEnabled")
        muteSpeakers = defaults.object(forKey: "muteSpeakers") as? Bool ?? true
        systemKeyMode = SystemKeyMode(rawValue: defaults.string(forKey: "systemKeyMode") ?? "") ?? .fullScreenOnly
        showStats = defaults.bool(forKey: "showStats")

        // The picture defaults changed (native resolution, automatic frame rate, a higher bitrate ceiling).
        // Earlier versions saved every setting whenever any one changed, so a stored value is as likely
        // the old default as a choice: take the new defaults once.
        let stored = defaults.integer(forKey: "pictureDefaults")
        if stored < 2 {
            for key in ["quality", "maxFPS", "maxBitrateMbps"] { defaults.removeObject(forKey: key) }
        }
        // Smooth motion is a different thing now: frames are locked to the display's refreshes, where they
        // used to be handed over on a timer that the display then rounded as it pleased. Having switched the
        // old one off says nothing about wanting this one off, and without it motion over Wi-Fi judders.
        if stored < 3 { defaults.removeObject(forKey: "smoothPlayout") }
        if stored < AppModel.pictureDefaultsVersion { defaults.set(AppModel.pictureDefaultsVersion, forKey: "pictureDefaults") }
        var v = ViewerSettings()
        v.quality = StreamQuality(rawValue: defaults.string(forKey: "quality") ?? "") ?? v.quality
        v.maxFPS = defaults.object(forKey: "maxFPS") as? Int ?? v.maxFPS
        v.maxBitrateMbps = defaults.object(forKey: "maxBitrateMbps") as? Int ?? v.maxBitrateMbps
        v.chroma444 = defaults.bool(forKey: "chroma444")
        v.echoCancellation = defaults.object(forKey: "echoCancellation") as? Bool ?? true
        v.cameraMode = DeviceMode(rawValue: defaults.string(forKey: "cameraMode") ?? "") ?? .auto
        v.micMode = DeviceMode(rawValue: defaults.string(forKey: "micMode") ?? "") ?? .auto
        v.playAudio = defaults.object(forKey: "playAudio") as? Bool ?? true
        v.smoothPlayout = defaults.object(forKey: "smoothPlayout") as? Bool ?? true
        v.syncClipboard = defaults.object(forKey: "syncClipboard") as? Bool ?? true
        v.display = (defaults.object(forKey: "remoteDisplay") as? Int).flatMap { RemoteDisplayChoice(rawValue: UInt8(clamping: $0)) } ?? v.display
        viewerSettings = v

        if let saved = HostKeyStore.load() {
            accessKey = saved
        } else {
            let fresh = AccessKey.generate()
            HostKeyStore.save(fresh)
            accessKey = fresh
        }

        server.onEvent = { [weak self] event in self?.handle(event) }
        cameraInstaller.onStatus = { [weak self] status in
            self?.cameraStatus = status
            // The device takes a moment to appear after activation.
            DispatchQueue.main.asyncAfter(deadline: .now() + 1.5) { self?.refreshStatus() }
        }
        browser.onChange = { [weak self] hosts in self?.discovered = hosts }
    }

    /// Called once at launch.
    func start(arguments: LaunchArguments) {
        if let p = arguments.port { port = p }
        keyOverride = arguments.key.flatMap { AccessKey.isValid($0) ? AccessKey.format($0) : nil }
        if let keyOverride { accessKey = keyOverride }
        browser.start(excludingName: hostName)
        refreshStatus()
        let timer = Timer(timeInterval: 1.0, repeats: true) { [weak self] _ in self?.refreshStatus() }
        RunLoop.main.add(timer, forMode: .common)
        statusTimer = timer
        if arguments.host, !hostEnabled {
            persistHostChoice = false // asked for on the command line: this run only
            hostEnabled = true // starts hosting
            persistHostChoice = true
        } else if hostEnabled {
            startHosting()
        }
        if arguments.setup {
            if !hostEnabled { hostEnabled = true } // saved, so sharing stays on after a restart
            setLaunchAtLogin(true)
            if cameraExtensionBundled { installCamera() }
        }
        if arguments.viewOnly { viewerSettings.viewOnly = true }
        if let target = arguments.connect {
            connect(to: target, accessKey: arguments.key ?? savedKey(for: target) ?? "")
        }
    }

    // MARK: Hosting

    private func startHosting() {
        // A Mac that is being shared must stay reachable: don't let it idle-sleep (the display still may).
        if sleepGuard == nil {
            sleepGuard = ProcessInfo.processInfo.beginActivity(options: [.idleSystemSleepDisabled], reason: "RemoteMac is sharing this Mac")
        }
        hostStatus = .starting
        MainActor.assumeIsolated { HostDisplayManager.shared.setSharing(true) }
        server.start(config: HostConfiguration(accessKey: accessKey, hostName: hostName, port: port, muteSpeakers: muteSpeakers))
    }

    private func stopHosting() {
        server.stop()
        MainActor.assumeIsolated { HostDisplayManager.shared.setSharing(false) }
        if let sleepGuard { ProcessInfo.processInfo.endActivity(sleepGuard) }
        sleepGuard = nil
    }

    func disconnectClient() { server.disconnectClient() }

    func regenerateAccessKey() {
        let fresh = AccessKey.generate()
        HostKeyStore.save(fresh)
        accessKey = fresh
        keyOverride = nil
        if hostEnabled { startHosting() } // drops any current viewer; they need the new key
    }

    private func handle(_ event: HostServer.Event) {
        switch event {
        case let .listening(port):
            hostStatus = .listening(port: port)
        case .stopped:
            hostStatus = .off
            connectedClient = nil
        case let .failed(message):
            hostStatus = .failed(message)
        case let .clientConnected(name):
            connectedClient = name
            lastHostMessage = nil
        case let .clientDisconnected(reason):
            connectedClient = nil
            hostStats = nil
            lastHostMessage = reason
        }
    }

    // MARK: Permissions and add-ons

    private let statusQueue = DispatchQueue(label: "remotemac.status", qos: .utility)
    private var statusBusy = false

    /// Re-reads permissions and add-on state. The system queries take ~25 ms together, so they run off the
    /// main thread — this fires every second, and a viewer's input forwarding must never wait on it.
    func refreshStatus() {
        let stats = connectedClient != nil ? server.currentStats : nil
        if stats != nil || hostStats != nil { hostStats = stats }
        guard !statusBusy else { return }
        statusBusy = true
        statusQueue.async { [weak self] in
            let screen = CGPreflightScreenCaptureAccess()
            let accessibility = CGPreflightPostEventAccess()
            let mic = VirtualMic.isAvailable
            let camera = VirtualCameraFeeder.isAvailable
            let login = SMAppService.mainApp.status == .enabled
            DispatchQueue.main.async {
                guard let self else { return }
                self.statusBusy = false
                // Only publish real changes: every assignment re-renders the windows.
                if self.screenRecordingGranted != screen { self.screenRecordingGranted = screen }
                if self.accessibilityGranted != accessibility { self.accessibilityGranted = accessibility }
                if self.micDriverAvailable != mic { self.micDriverAvailable = mic }
                if self.launchAtLogin != login { self.launchAtLogin = login }
                if camera {
                    if self.cameraStatus != .installed { self.cameraStatus = .installed }
                } else if self.cameraStatus == .unknown || self.cameraStatus == .installed {
                    self.cameraStatus = .notInstalled
                }
            }
        }
    }

    func requestScreenRecording() {
        if !CGRequestScreenCaptureAccess() {
            NSWorkspace.shared.open(URL(string: "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture")!)
        }
    }

    func requestAccessibility() {
        let options = [kAXTrustedCheckOptionPrompt.takeUnretainedValue() as String: true] as CFDictionary
        if !AXIsProcessTrustedWithOptions(options) {
            NSWorkspace.shared.open(URL(string: "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility")!)
        }
    }

    var cameraExtensionBundled: Bool { CameraExtensionInstaller.isBundled }
    var micDriverBundled: Bool { VirtualMic.bundledDriverURL != nil }

    func installCamera() {
        // Feeding the virtual camera goes through the camera subsystem, which needs this Mac's camera permission.
        AVCaptureDevice.requestAccess(for: .video) { _ in }
        cameraInstaller.install()
    }

    func uninstallCamera() { cameraInstaller.uninstall() }

    func installMicDriver() {
        micDriverMessage = nil
        DispatchQueue.global(qos: .userInitiated).async {
            let error = VirtualMic.install()
            DispatchQueue.main.asyncAfter(deadline: .now() + (error == nil ? 2.5 : 0)) { [weak self] in
                self?.micDriverMessage = error
                self?.refreshStatus()
            }
        }
    }

    func uninstallMicDriver() {
        DispatchQueue.global(qos: .userInitiated).async {
            let error = VirtualMic.uninstall()
            DispatchQueue.main.asyncAfter(deadline: .now() + 2) { [weak self] in
                self?.micDriverMessage = error
                self?.refreshStatus()
            }
        }
    }

    func setLaunchAtLogin(_ on: Bool) {
        do {
            if on { try SMAppService.mainApp.register() } else { try SMAppService.mainApp.unregister() }
        } catch {
            Log.error("launch at login: \(error.localizedDescription)")
        }
        launchAtLogin = SMAppService.mainApp.status == .enabled
    }

    // MARK: Viewing

    func savedKey(for target: ViewerTarget) -> String? {
        Keychain.get(service: AppModel.savedKeyService, account: target.displayName)
    }

    func forgetKey(for target: ViewerTarget) {
        Keychain.delete(service: AppModel.savedKeyService, account: target.displayName)
    }

    @discardableResult
    func connect(to target: ViewerTarget, accessKey: String) -> ViewerSession {
        let session = ViewerSession(target: target, accessKey: accessKey, settings: viewerSettings)
        sessions.append(session)
        let controller = ViewerWindowController(session: session, model: self)
        windowControllers[session.id] = controller
        controller.showWindow(nil)
        // Remember the key once it has actually worked; forget a saved one that stopped working,
        // so the next attempt asks for it again.
        sessionObservers[session.id] = session.$state.sink { [weak self] state in
            switch state {
            case .connected:
                Keychain.set(AccessKey.normalize(accessKey), service: AppModel.savedKeyService, account: target.displayName)
            case let .ended(message?) where message.localizedCaseInsensitiveContains("access key"):
                self?.forgetKey(for: target)
            default:
                break
            }
        }
        return session
    }

    func close(_ session: ViewerSession) {
        session.disconnect()
        sessions.removeAll { $0.id == session.id }
        sessionObservers.removeValue(forKey: session.id)
        windowControllers.removeValue(forKey: session.id)
    }

    private func saveViewerSettings() {
        let v = viewerSettings
        defaults.set(v.quality.rawValue, forKey: "quality")
        defaults.set(v.maxFPS, forKey: "maxFPS")
        defaults.set(v.maxBitrateMbps, forKey: "maxBitrateMbps")
        defaults.set(v.chroma444, forKey: "chroma444")
        defaults.set(v.echoCancellation, forKey: "echoCancellation")
        defaults.set(v.cameraMode.rawValue, forKey: "cameraMode")
        defaults.set(v.micMode.rawValue, forKey: "micMode")
        defaults.set(v.playAudio, forKey: "playAudio")
        defaults.set(v.smoothPlayout, forKey: "smoothPlayout")
        defaults.set(v.syncClipboard, forKey: "syncClipboard")
        defaults.set(Int(v.display.rawValue), forKey: "remoteDisplay")
        for s in sessions { s.settings = v }
    }
}

/// Command-line switches, mainly for scripting and testing. Values are attached with "=" so that
/// AppKit never mistakes one for a document to open:
///   --host                      share this Mac for this run
///   --connect=<host[:port]>     open a viewer to that address
///   --key=<access key>          key to host with / connect with (not saved when hosting)
///   --view-only                 with --connect: watch without sending keyboard or mouse
///   --port=<n>                  listen port
///   --selftest=<seconds>        host + viewer in this process over loopback, print stats, exit
///   --setup                     first-run setup for a host: install the camera extension, turn on
///                               sharing (saved) and open at login. Used by install.sh.
struct LaunchArguments {
    var host = false
    var connect: ViewerTarget?
    var key: String?
    var port: UInt16?
    var viewOnly = false
    var selfTestSeconds: Double?
    var setup = false

    static func parse(_ args: [String] = CommandLine.arguments) -> LaunchArguments {
        var result = LaunchArguments()
        var it = args.dropFirst().makeIterator()
        while let token = it.next() {
            guard token.hasPrefix("--") else { continue }
            // "--name=value", or "--name value" for the options that take one.
            let parts = token.split(separator: "=", maxSplits: 1, omittingEmptySubsequences: false)
            let name = String(parts[0])
            var inline: String? = parts.count > 1 ? String(parts[1]) : nil
            func value() -> String? {
                if let v = inline {
                    inline = nil
                    return v
                }
                return it.next()
            }
            switch name {
            case "--host":
                result.host = true
            case "--setup":
                result.setup = true
            case "--view-only":
                result.viewOnly = true
            case "--connect":
                guard let v = value(), !v.isEmpty else { break }
                let pieces = v.split(separator: ":")
                if pieces.count == 2, let p = UInt16(pieces[1]) {
                    result.connect = .address(host: String(pieces[0]), port: p)
                } else {
                    result.connect = .address(host: v, port: RemoteMacService.defaultPort)
                }
            case "--key":
                result.key = value()
            case "--port":
                result.port = value().flatMap { UInt16($0) }
            case "--selftest":
                result.selfTestSeconds = value().flatMap { Double($0) } ?? 5
            default:
                break
            }
        }
        return result
    }
}
