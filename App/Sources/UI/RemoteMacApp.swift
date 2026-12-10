import AppKit
import RemoteMacKit
import SwiftUI

@main
struct RemoteMacApp: App {
    @NSApplicationDelegateAdaptor(AppDelegate.self) private var delegate
    @StateObject private var model = AppModel.shared

    var body: some Scene {
        Window("RemoteMac", id: "main") {
            MainView()
                .environmentObject(model)
        }
        .windowResizability(.contentSize)
        .defaultPosition(.center)
        .commands {
            CommandGroup(replacing: .newItem) {}
        }

        MenuBarExtra {
            MenuBarContent()
                .environmentObject(model)
        } label: {
            Image(systemName: model.connectedClient != nil ? "rectangle.inset.filled.and.person.filled" : "macbook.and.iphone")
        }
    }
}

final class AppDelegate: NSObject, NSApplicationDelegate {
    private var selfTest: SelfTest?

    func applicationDidFinishLaunching(_ notification: Notification) {
        let arguments = LaunchArguments.parse()
        if let seconds = arguments.selfTestSeconds {
            Log.mirrorToStderr = true
            let test = SelfTest(seconds: seconds, port: arguments.port ?? 47990)
            selfTest = test
            test.run()
            return
        }
        AppModel.shared.start(arguments: arguments)
    }

    /// Keep serving from the menu bar when the window is closed.
    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool { false }

    func applicationShouldHandleReopen(_ sender: NSApplication, hasVisibleWindows flag: Bool) -> Bool { true }
}

private struct MenuBarContent: View {
    @EnvironmentObject private var model: AppModel
    @Environment(\.openWindow) private var openWindow

    var body: some View {
        switch model.hostStatus {
        case .off:
            Text("Not sharing this Mac")
        case .starting:
            Text("Starting…")
        case .listening:
            Text(model.connectedClient.map { "Controlled by \($0)" } ?? "Sharing: waiting for a viewer")
        case let .failed(message):
            Text("Sharing failed: \(message)")
        }
        if model.connectedClient != nil {
            Button("Disconnect Viewer") { model.disconnectClient() }
        }
        Toggle("Share This Mac", isOn: $model.hostEnabled)
        Divider()
        Button("Open RemoteMac…") {
            openWindow(id: "main")
            NSApp.activate(ignoringOtherApps: true)
        }
        Button("Quit RemoteMac") { NSApp.terminate(nil) }
            .keyboardShortcut("q")
    }
}

/// `--selftest N`: run a host and a viewer in this process over loopback for N seconds using the
/// real capture, encode, transport, decode and display path, then print what happened and exit.
///
/// Environment: REMOTEMAC_QUALITY=fast|balanced|sharp, REMOTEMAC_444=1, REMOTEMAC_FPS=n, REMOTEMAC_SMOOTH=0,
/// REMOTEMAC_WINDOW=WxH (window size in points; default 1280x800) or REMOTEMAC_WINDOW=full (the whole screen),
/// REMOTEMAC_DISPLAY=matched|own (stream a display made to fit the window — beside this Mac's screens, which
/// are left alone — or this Mac's own; default: automatic), REMOTEMAC_SWITCH_DISPLAY=matched|own (change that
/// choice half way), REMOTEMAC_RESIZE=WxH (resize the window half way),
/// REMOTEMAC_TEST_INPUT=1 (briefly moves the pointer and taps F19 to prove input injection works),
/// REMOTEMAC_TEST_MIC=1 (sends this Mac's microphone through the uplink; needs microphone permission),
/// REMOTEMAC_TEST_CLIPBOARD=name (keeps a pasteboard of that name, not this Mac's clipboard, the same as the
/// host's: what is put on it goes to the host, and what the host copies comes to it),
/// REMOTEMAC_TEST_CAMERA=1 (the viewer's camera on Automatic: this Mac's camera is sent while an app on the
/// host has the RemoteMac Camera open, which something else has to do; needs camera permission),
/// REMOTEMAC_JITTER=ms, REMOTEMAC_LOSS=percent, REMOTEMAC_STALL=ms (make the network between the two halves
/// behave like Wi-Fi: packets held up by a random time up to so many milliseconds, lost, or all stopped for
/// so long every 2.5 s),
/// REMOTEMAC_SELFTEST_HOST=host[:port] with REMOTEMAC_SELFTEST_KEY=key (test the viewer half against a host
/// that is already running — another build of this app, or the Rust `rmhost` — instead of starting one here).
final class SelfTest {
    private let seconds: Double
    private let port: UInt16
    private let server = HostServer()
    private var session: ViewerSession?
    private var window: NSWindow?
    private var samples: [ViewerStats] = []
    private var timer: Timer?
    private var inputResult = "not run"
    private var testMic = false
    private var testCamera = false
    /// The host is one already running, not one started here: what reached it is for it to say.
    private var hostIsElsewhere = false
    private var micPackets = 0
    private var micPeak: Float = 0
    private var failures: [String] = []
    private var wantsMadeDisplay = false
    private var madeDisplayWindow: NSWindow?
    private var sawMadeDisplay = false

    init(seconds: Double, port: UInt16) {
        self.seconds = seconds
        self.port = port
    }

    func run() {
        setvbuf(stdout, nil, _IOLBF, 0) // line-buffered even when piped, so progress is visible live
        let env = ProcessInfo.processInfo.environment
        let external = env["REMOTEMAC_SELFTEST_HOST"].flatMap { $0.isEmpty ? nil : $0 }
        let key = external == nil ? AccessKey.generate() : (env["REMOTEMAC_SELFTEST_KEY"] ?? "")
        print("selftest: screen recording=\(CGPreflightScreenCaptureAccess()) accessibility=\(CGPreflightPostEventAccess()) " +
              "virtual camera=\(VirtualCameraFeeder.isAvailable) virtual mic=\(VirtualMic.isAvailable)")
        var target = ViewerTarget.address(host: "127.0.0.1", port: port)
        if let external {
            let pieces = external.split(separator: ":")
            if pieces.count == 2, let p = UInt16(pieces[1]) {
                target = .address(host: String(pieces[0]), port: p)
            } else {
                target = .address(host: external, port: RemoteMacService.defaultPort)
            }
            print("selftest: the host is the one already running at \(external)")
            hostIsElsewhere = true
        } else {
            server.onEvent = { event in print("selftest host: \(event)") }
            server.start(config: HostConfiguration(accessKey: key, hostName: "selftest", port: port, muteSpeakers: false, advertise: false))
        }

        var settings = ViewerSettings()
        settings.cameraMode = .off
        settings.micMode = .off
        settings.playAudio = false
        settings.syncClipboard = false
        settings.viewOnly = true // host and viewer are the same Mac: forwarding the pointer would fight the real one
        if let q = env["REMOTEMAC_QUALITY"].flatMap(StreamQuality.init(rawValue:)) { settings.quality = q }
        if env["REMOTEMAC_444"] != nil { settings.chroma444 = true }
        if env["REMOTEMAC_SMOOTH"] == "0" { settings.smoothPlayout = false }
        if let fps = env["REMOTEMAC_FPS"].flatMap({ Int($0) }) { settings.maxFPS = fps }
        let displayChoices: [String: RemoteDisplayChoice] = ["matched": .matched, "own": .hostsOwn]
        if let choice = env["REMOTEMAC_DISPLAY"].flatMap({ displayChoices[$0] }) { settings.display = choice }
        let switchTo = env["REMOTEMAC_SWITCH_DISPLAY"].flatMap { displayChoices[$0] }
        if settings.display == .matched || switchTo == .matched {
            wantsMadeDisplay = true
            // Whoever runs the test is using this Mac's screens: don't make them mirror the test's display.
            MainActor.assumeIsolated { HostDisplayManager.shared.leavesOtherDisplaysAlone = true }
        }
        if let switchTo {
            DispatchQueue.main.asyncAfter(deadline: .now() + seconds / 2) { [weak self] in
                print("selftest: asking for display \(switchTo)")
                self?.session?.settings.display = switchTo
            }
        }
        testMic = env["REMOTEMAC_TEST_MIC"] != nil
        if testMic { settings.micMode = .on }
        if let name = env["REMOTEMAC_TEST_CLIPBOARD"], !name.isEmpty {
            ClipboardSync.standInName = name
            settings.syncClipboard = true
        }
        testCamera = env["REMOTEMAC_TEST_CAMERA"] != nil
        if testCamera { settings.cameraMode = .auto }
        let session = ViewerSession(target: target, accessKey: key, settings: settings)
        session.assumeHostDevices = testMic
        let jitter = env["REMOTEMAC_JITTER"].flatMap { Double($0) } ?? 0, loss = env["REMOTEMAC_LOSS"].flatMap { Double($0) } ?? 0
        let stall = env["REMOTEMAC_STALL"].flatMap { Double($0) } ?? 0
        if jitter > 0 || loss > 0 || stall > 0 {
            session.impairment = ImpairedLink.Impairment(lossRate: loss / 100, jitter: jitter / 1000, stall: stall / 1000)
            print(String(format: "selftest: the network is made worse: up to %.0f ms of jitter, %.1f%% loss, a %.0f ms stall every 2.5 s", jitter, loss, stall))
        }
        self.session = session

        // A real window, so frames go all the way to the display layer.
        let view = RemoteDisplayView(session: session)
        // The test picture has to really be on screen for the capture to see it change, whatever is in
        // front — including another app's full-screen Space. Only a non-activating panel owned by an
        // accessory app is allowed there.
        NSApp.setActivationPolicy(.accessory)
        var contentRect = NSRect(x: 80, y: 80, width: 1280, height: 800)
        if let wanted = env["REMOTEMAC_WINDOW"] {
            let parts = wanted.split(separator: "x").compactMap { Double($0) }
            if wanted == "full", let screen = NSScreen.main {
                contentRect = screen.frame
            } else if parts.count == 2 {
                contentRect.size = NSSize(width: parts[0], height: parts[1])
            }
        }
        let fullScreen = env["REMOTEMAC_WINDOW"] == "full"
        let window = NSPanel(contentRect: contentRect, styleMask: fullScreen ? [.borderless, .nonactivatingPanel] : [.titled, .resizable, .nonactivatingPanel],
                             backing: .buffered, defer: false)
        window.title = "RemoteMac self-test"
        window.contentView = view
        window.level = .statusBar
        window.hidesOnDeactivate = false
        window.isFloatingPanel = true
        window.collectionBehavior = [.canJoinAllSpaces, .fullScreenAuxiliary, .stationary]
        window.orderFrontRegardless()
        self.window = window

        // Something that changes on every display refresh, so the capture has a full-rate stream to carry.
        let mover = CALayer()
        mover.backgroundColor = NSColor.systemOrange.cgColor
        mover.frame = CGRect(x: 0, y: 0, width: 60, height: 12)
        mover.zPosition = 10
        view.layer?.addSublayer(mover)
        let slide = CABasicAnimation(keyPath: "position.x")
        slide.fromValue = 30
        slide.toValue = contentRect.width - 30
        slide.duration = 1.5
        slide.autoreverses = true
        slide.repeatCount = .infinity
        mover.add(slide, forKey: "slide")

        timer = Timer.scheduledTimer(withTimeInterval: 1, repeats: true) { [weak self] _ in
            guard let self, let s = self.session else { return }
            if s.state == .connected, s.stats.fps > 0 { self.samples.append(s.stats) }
            self.animateMadeDisplay()
            if s.streamInfo?.displayMadeForViewer == true { self.sawMadeDisplay = true }
            let display = s.streamInfo.map { "\($0.displayMadeForViewer ? "made to fit" : "own") \($0.displayPointsWidth)x\($0.displayPointsHeight)pt \($0.displayRefresh)Hz" } ?? "?"
            print(String(format: "selftest viewer: state=%@ %dx%d%@ @%d on glass=%.0f fps (received %.0f, skipped %d, hitches %d, glass %.0f Hz) latency=%.1fms (p95 %.1f) spacing p95=%.1fms max=%.1fms waited=%.1fms decode=%.1fms %.1fMbps rtt=%.2fms repaired=%d keyreq=%d audio=%d display=%@",
                         "\(s.state)", s.stats.width, s.stats.height, s.stats.chroma444 ? " 4:4:4" : "", Int(s.streamInfo?.fps ?? 0), s.stats.fps, s.stats.receivedFPS, s.stats.skipped, s.stats.hitches,
                         s.stats.displayHz, s.stats.latencyMs, s.stats.latencyP95Ms,
                         s.stats.frameIntervalP95Ms, s.stats.frameIntervalMaxMs, s.stats.playoutDelayMs, s.stats.decodeMs, s.stats.bitrateMbps, s.stats.rttMs,
                         s.stats.lostPackets, s.stats.keyframeRequests, s.stats.audioPackets, display))
            if self.testCamera || self.testMic {
                print("selftest viewer: the host wants camera=\(s.hostWantsCamera) microphone=\(s.hostWantsMic); sending camera=\(s.cameraLive) microphone=\(s.micLive)")
            }
            if let h = self.server.currentStats {
                print(String(format: "selftest host:   %dx%d captured=%.0f sent=%.0f lost=%.0f fps encode=%.1fms bitrate=%.1f/%.0fMbps  mic packets=%d peak=%.3f (viewer mic live=%@)",
                             h.width, h.height, h.capturedFPS, h.fps, h.lostFPS, h.encodeMs, h.bitrateMbps, h.targetMbps, h.micPackets, h.micPeak, "\(s.micLive)"))
                self.micPackets = h.micPackets
                self.micPeak = max(self.micPeak, h.micPeak)
            }
        }
        if env["REMOTEMAC_TEST_INPUT"] != nil {
            DispatchQueue.main.asyncAfter(deadline: .now() + min(3, seconds / 2)) { [weak self] in self?.testInput() }
        }
        if let parts = env["REMOTEMAC_RESIZE"]?.split(separator: "x").compactMap({ Double($0) }), parts.count == 2 {
            DispatchQueue.main.asyncAfter(deadline: .now() + seconds / 2) { [weak self] in
                print("selftest: resizing the window to \(Int(parts[0]))x\(Int(parts[1]))")
                self?.window?.setContentSize(NSSize(width: parts[0], height: parts[1]))
            }
        }
        DispatchQueue.main.asyncAfter(deadline: .now() + seconds) { [weak self] in self?.finish() }
    }

    /// A display made for the viewer sits beside this Mac's screens during the test, with nothing on it.
    /// Put something there that changes on every refresh, and keep it filling the display as it resizes.
    private func animateMadeDisplay() {
        let id = HostDisplayManager.currentID
        guard wantsMadeDisplay, id != 0,
              let screen = NSScreen.screens.first(where: { ($0.deviceDescription[NSDeviceDescriptionKey("NSScreenNumber")] as? NSNumber)?.uint32Value == id }) else { return }
        if let existing = madeDisplayWindow {
            if existing.frame != screen.frame { existing.setFrame(screen.frame, display: true) }
            return
        }
        let panel = NSPanel(contentRect: screen.frame, styleMask: [.borderless, .nonactivatingPanel], backing: .buffered, defer: false)
        let content = NSView(frame: NSRect(origin: .zero, size: screen.frame.size))
        content.wantsLayer = true
        content.layer?.backgroundColor = NSColor.darkGray.cgColor
        let mover = CALayer()
        mover.backgroundColor = NSColor.systemOrange.cgColor
        mover.frame = CGRect(x: 0, y: 120, width: 90, height: 90)
        content.layer?.addSublayer(mover)
        let slide = CABasicAnimation(keyPath: "position.x")
        slide.fromValue = 45
        slide.toValue = 900
        slide.duration = 1.5
        slide.autoreverses = true
        slide.repeatCount = .infinity
        mover.add(slide, forKey: "slide")
        panel.contentView = content
        panel.level = .statusBar
        panel.hidesOnDeactivate = false
        panel.setFrame(screen.frame, display: true)
        panel.orderFrontRegardless()
        madeDisplayWindow = panel
    }

    /// Sends a pointer move and an F19 key press through the whole chain and checks the system saw them.
    private func testInput() {
        guard let session, session.state == .connected else {
            failures.append("input: not connected")
            return
        }
        let original = CGEvent(source: nil)?.location ?? .zero
        let bounds = CGDisplayBounds(CGMainDisplayID())
        let expected = CGPoint(x: bounds.minX + bounds.width * 0.25, y: bounds.minY + bounds.height * 0.75)
        session.send(.mouseMove(x: 0.25, y: 0.75, dx: 0, dy: 0), force: true)
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.15) { [self] in
            let landed = CGEvent(source: nil)?.location ?? .zero
            let moved = abs(landed.x - expected.x) < 2 && abs(landed.y - expected.y) < 2
            CGWarpMouseCursorPosition(original)
            session.send(.key(code: 80, down: true, isRepeat: false, modifiers: 0), force: true) // F19: bound to nothing
            DispatchQueue.main.asyncAfter(deadline: .now() + 0.15) { [self] in
                let down = CGEventSource.keyState(.combinedSessionState, key: 80)
                session.send(.key(code: 80, down: false, isRepeat: false, modifiers: 0), force: true)
                DispatchQueue.main.asyncAfter(deadline: .now() + 0.15) { [self] in
                    let up = !CGEventSource.keyState(.combinedSessionState, key: 80)
                    inputResult = "pointer \(moved ? "ok" : "FAILED (at \(landed), wanted \(expected))"), key down \(down ? "ok" : "FAILED"), key up \(up ? "ok" : "FAILED")"
                    if !(moved && down && up) { failures.append("input: \(inputResult)") }
                }
            }
        }
    }

    private func finish() {
        timer?.invalidate()
        // Skip the first second: it includes connection set-up and the first keyframe.
        let steady = Array(samples.dropFirst())
        if steady.isEmpty { failures.append("no video was decoded (state: \(String(describing: session?.state)))") }
        if !steady.isEmpty {
            let fps = steady.map(\.fps).reduce(0, +) / Double(steady.count)
            let latency = steady.map(\.latencyMs).sorted()[steady.count / 2]
            let latencyP95 = steady.map(\.latencyP95Ms).max() ?? 0
            let pacing = steady.map(\.frameIntervalP95Ms).sorted()[steady.count / 2]
            let worstGap = steady.map(\.frameIntervalMaxMs).max() ?? 0
            let hitches = steady.map(\.hitches).reduce(0, +), skipped = steady.map(\.skipped).reduce(0, +)
            print(String(format: "selftest summary: %d s steady, mean %.1f fps on the glass, %d hitches, %d frames skipped, latency to the glass median %.1f ms / worst p95 %.1f ms, frame spacing p95 %.1f ms / worst %.1f ms, audio packets %d, input: %@",
                         steady.count, fps, hitches, skipped, latency, latencyP95, pacing, worstGap, steady.last?.audioPackets ?? 0, inputResult))
            if (steady.last?.audioPackets ?? 0) == 0 { failures.append("no system audio arrived") }
            if wantsMadeDisplay, !sawMadeDisplay { failures.append("the stream never came from a display made for the viewer") }
            if testMic, hostIsElsewhere {
                print("selftest microphone: sent to the host that was already running, which counts what reached it")
            } else if testMic {
                print(String(format: "selftest microphone: %d packets reached the host (%.0f/s expected 200), peak level %.3f", micPackets, Double(micPackets) / Double(max(1, samples.count)), micPeak))
                if micPackets < 100 * steady.count { failures.append("microphone audio did not reach the host") }
                if micPeak <= 0 { failures.append("microphone audio was pure silence") }
            }
        }
        print(failures.isEmpty ? "selftest result: PASS" : "selftest result: FAIL  \(failures.joined(separator: "; "))")
        session?.disconnect()
        server.stop()
        let ok = failures.isEmpty
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.4) { exit(ok ? 0 : 1) }
    }
}
