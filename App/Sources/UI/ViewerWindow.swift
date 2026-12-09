import AppKit
import Combine
import RemoteMacKit
import SwiftUI

/// One window showing one remote Mac.
final class ViewerWindowController: NSWindowController, NSWindowDelegate {
    private let session: ViewerSession
    private weak var model: AppModel?
    private var cancellables: Set<AnyCancellable> = []

    init(session: ViewerSession, model: AppModel) {
        self.session = session
        self.model = model
        let hosting = NSHostingController(rootView: ViewerRootView(session: session).environmentObject(model))
        hosting.sceneBridgingOptions = [.toolbars, .title]
        let window = NSWindow(contentViewController: hosting)
        window.styleMask = [.titled, .closable, .miniaturizable, .resizable]
        window.title = session.hostName
        window.collectionBehavior = [.fullScreenPrimary]
        window.isReleasedWhenClosed = false
        window.tabbingMode = .disallowed
        window.backgroundColor = .black
        window.contentMinSize = NSSize(width: 480, height: 300)
        // Start large: most of the screen, 16:10. The view snaps it to the remote display's shape once known.
        let visible = (NSScreen.main ?? NSScreen.screens.first)?.visibleFrame ?? NSRect(x: 0, y: 0, width: 1440, height: 900)
        let width = min(visible.width * 0.9, 1728)
        window.setContentSize(NSSize(width: width, height: min(visible.height * 0.9, width / 1.6)))
        window.center()
        super.init(window: window)
        window.delegate = self
        session.$hostName.receive(on: DispatchQueue.main).sink { [weak window] name in window?.title = name }.store(in: &cancellables)
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError("init(coder:) has not been implemented") }

    override func showWindow(_ sender: Any?) {
        super.showWindow(sender)
        if ProcessInfo.processInfo.environment["REMOTEMAC_NO_ACTIVATE"] != nil {
            window?.orderFront(sender) // automated runs: don't take the keyboard away from whoever is working
            return
        }
        window?.makeKeyAndOrderFront(sender)
        NSApp.activate(ignoringOtherApps: true)
    }

    func windowWillClose(_ notification: Notification) {
        model?.close(session)
    }
}

struct ViewerRootView: View {
    @ObservedObject var session: ViewerSession
    @EnvironmentObject private var model: AppModel

    var body: some View {
        ZStack {
            RemoteDisplayRepresentable(session: session, systemKeyMode: model.systemKeyMode)
            overlay
            if model.showStats, session.state == .connected {
                StatsHUD(stats: session.stats, info: session.streamInfo)
                    .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
                    .padding(10)
                    .allowsHitTesting(false)
            }
        }
        .background(Color.black)
        .toolbar {
            ToolbarItemGroup(placement: .primaryAction) {
                deviceMenu(title: "Camera", on: "video.fill", off: "video.slash", live: session.cameraLive, available: session.hostHasCamera,
                           mode: $model.viewerSettings.cameraMode, unavailableHint: "Install the RemoteMac Camera on the other Mac to use this.")
                deviceMenu(title: "Microphone", on: "mic.fill", off: "mic.slash", live: session.micLive, available: session.hostHasMic,
                           mode: $model.viewerSettings.micMode, unavailableHint: "Install the RemoteMac Microphone on the other Mac to use this.")
                Menu {
                    Picker("Quality", selection: $model.viewerSettings.quality) {
                        ForEach(StreamQuality.allCases) { Text($0.label).tag($0) }
                    }
                    Picker("Frame Rate", selection: $model.viewerSettings.maxFPS) {
                        Text("Automatic").tag(ViewerSettings.automaticFPS)
                        Text("30 fps").tag(30)
                        Text("60 fps").tag(60)
                        Text("120 fps").tag(120)
                    }
                    Picker("Remote Display", selection: $model.viewerSettings.display) {
                        Text("Automatic").tag(RemoteDisplayChoice.automatic)
                        Text("Made to Fit This Window").tag(RemoteDisplayChoice.matched)
                        Text("The Other Mac's Own").tag(RemoteDisplayChoice.hostsOwn)
                    }
                    Toggle("Sharper Coloured Text (4:4:4)", isOn: $model.viewerSettings.chroma444)
                    Toggle("Smooth Motion", isOn: $model.viewerSettings.smoothPlayout)
                    Divider()
                    Toggle("Play Sound From the Other Mac", isOn: $model.viewerSettings.playAudio)
                    Toggle("Cancel Echo", isOn: $model.viewerSettings.echoCancellation)
                    Toggle("Share Clipboard", isOn: $model.viewerSettings.syncClipboard)
                    Toggle("View Only (Don't Control)", isOn: $model.viewerSettings.viewOnly)
                    Divider()
                    Picker("Send System Shortcuts", selection: $model.systemKeyMode) {
                        ForEach(SystemKeyMode.allCases) { Text($0.label).tag($0) }
                    }
                    Toggle("Show Statistics", isOn: $model.showStats)
                } label: {
                    Label("Options", systemImage: "slider.horizontal.3")
                }
            }
        }
    }

    @ViewBuilder private var overlay: some View {
        switch session.state {
        case .idle, .connecting:
            VStack(spacing: 12) {
                ProgressView().controlSize(.large)
                Text("Connecting to \(session.hostName)…").foregroundStyle(.white.opacity(0.8))
            }
        case let .ended(message):
            VStack(spacing: 14) {
                Image(systemName: "bolt.horizontal.circle").font(.system(size: 40)).foregroundStyle(.white.opacity(0.7))
                Text(message ?? "Disconnected").foregroundStyle(.white).multilineTextAlignment(.center)
                HStack {
                    Button("Close") { NSApp.keyWindow?.performClose(nil) }
                    Button("Reconnect") {
                        let target = session.target, key = session.accessKey
                        NSApp.keyWindow?.performClose(nil)
                        model.connect(to: target, accessKey: key)
                    }
                    .keyboardShortcut(.defaultAction)
                }
            }
            .padding(30)
            .background(.ultraThinMaterial, in: RoundedRectangle(cornerRadius: 14))
            .frame(maxWidth: 420)
        case .connected:
            EmptyView()
        }
    }

    private func deviceMenu(title: String, on: String, off: String, live: Bool, available: Bool, mode: Binding<DeviceMode>, unavailableHint: String) -> some View {
        Menu {
            if available {
                Picker(title, selection: mode) {
                    ForEach(DeviceMode.allCases) { Text($0.label).tag($0) }
                }
                .pickerStyle(.inline)
            } else {
                Text(unavailableHint)
            }
        } label: {
            Label(title, systemImage: live ? on : off)
                .foregroundStyle(live ? Color.green : Color.primary)
        }
        .help(live ? "\(title) is being sent to \(session.hostName)" : "\(title) is off")
    }
}

private struct StatsHUD: View {
    let stats: ViewerStats
    let info: StreamInfo?

    /// What is behind the picture: the frame rate being streamed, and the display it is a picture of —
    /// which sets the most frames a second there can be, whatever was asked for.
    private var source: String {
        guard let info, info.fps > 0 else { return "" }
        var text = "  of \(info.fps)"
        if info.displayRefresh > 0 {
            text += info.displayMadeForViewer ? "  ·  display made to fit, \(info.displayRefresh) Hz" : "  ·  the other Mac's display, \(info.displayRefresh) Hz"
        }
        return text
    }

    /// Where frames went missing, if anywhere, read from the host's end to this one.
    private var hostLine: String? {
        guard let host = stats.host else { return nil }
        return String(format: "other Mac: screen changed %.0f×/s  sent %.0f  lost in encoder %.0f  encode %.1f ms  stutters of its own %.0f",
                      host.capturedFPS, host.sentFPS, host.lostFPS, host.encodeMs, host.captureGaps)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 2) {
            Text(String(format: "%d×%d%@  %.0f fps on screen", stats.width, stats.height, stats.chroma444 ? " 4:4:4" : "", stats.fps) + source)
            if let hostLine { Text(hostLine) }
            Text(String(format: "here: received %.0f  shown %.0f  skipped %d  hitches %d  ·  this display %.0f Hz", stats.receivedFPS, stats.fps, stats.skipped, stats.hitches, stats.displayHz))
            Text(String(format: "frame spacing p95 %.1f ms  worst %.1f ms", stats.frameIntervalP95Ms, stats.frameIntervalMaxMs))
            Text(String(format: "latency %.0f ms (p95 %.0f) to the glass  of which waiting for a refresh %.1f ms  decode %.1f ms", stats.latencyMs, stats.latencyP95Ms, stats.playoutDelayMs, stats.decodeMs))
            Text(String(format: "%.1f Mbps  rtt %.1f ms  repaired %d  keyframes %d", stats.bitrateMbps, stats.rttMs, stats.lostPackets, stats.keyframeRequests))
        }
        .font(.system(size: 11, design: .monospaced))
        .foregroundStyle(.white)
        .padding(.horizontal, 8)
        .padding(.vertical, 6)
        .background(Color.black.opacity(0.6), in: RoundedRectangle(cornerRadius: 6))
    }
}

struct RemoteDisplayRepresentable: NSViewRepresentable {
    let session: ViewerSession
    let systemKeyMode: SystemKeyMode

    func makeNSView(context: Context) -> RemoteDisplayView {
        let view = RemoteDisplayView(session: session)
        view.systemKeyMode = systemKeyMode
        return view
    }

    func updateNSView(_ view: RemoteDisplayView, context: Context) {
        if view.systemKeyMode != systemKeyMode { view.systemKeyMode = systemKeyMode }
    }
}
