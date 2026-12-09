import RemoteMacKit
import SwiftUI

struct MainView: View {
    @EnvironmentObject private var model: AppModel
    @State private var tab = 0

    var body: some View {
        VStack(spacing: 0) {
            Picker("", selection: $tab) {
                Text("Connect").tag(0)
                Text("Share This Mac").tag(1)
            }
            .pickerStyle(.segmented)
            .labelsHidden()
            .padding([.horizontal, .top], 16)
            .padding(.bottom, 8)

            if tab == 0 {
                ConnectPane()
            } else {
                SharePane()
            }
        }
        .frame(width: 460)
        .onAppear { if model.hostEnabled { tab = 1 } }
        .onChange(of: model.hostEnabled) { _, on in if on { tab = 1 } }
    }
}

// MARK: - Connect

private struct ConnectPane: View {
    @EnvironmentObject private var model: AppModel
    @State private var manualAddress = ""
    @State private var pendingTarget: ViewerTarget?
    @State private var keyEntry = ""

    var body: some View {
        Form {
            Section("Macs on this network") {
                if model.discovered.isEmpty {
                    HStack(spacing: 8) {
                        ProgressView().controlSize(.small)
                        Text("Looking for Macs running RemoteMac…").foregroundStyle(.secondary)
                    }
                } else {
                    ForEach(model.discovered) { host in
                        HStack {
                            Image(systemName: "desktopcomputer")
                            Text(host.name)
                            Spacer()
                            Button("Connect") { begin(.bonjour(host)) }
                        }
                    }
                }
            }
            Section("Connect by address") {
                HStack {
                    TextField("Hostname or IP", text: $manualAddress, prompt: Text("mini.local or 100.64.0.5"))
                        .labelsHidden()
                        .onSubmit(connectManual)
                    Button("Connect", action: connectManual)
                        .disabled(manualAddress.trimmingCharacters(in: .whitespaces).isEmpty)
                }
            }
            Section("Picture") {
                Picker("Quality", selection: $model.viewerSettings.quality) {
                    ForEach(StreamQuality.allCases) { Text($0.label).tag($0) }
                }
                Picker("Frame rate", selection: $model.viewerSettings.maxFPS) {
                    Text("Automatic (up to 120 fps)").tag(ViewerSettings.automaticFPS)
                    Text("120 fps").tag(120)
                    Text("60 fps").tag(60)
                    Text("30 fps").tag(30)
                }
                Toggle("Sharper coloured text (4:4:4)", isOn: $model.viewerSettings.chroma444)
                Toggle("Smooth motion (holds frames a few milliseconds to keep them evenly spaced)", isOn: $model.viewerSettings.smoothPlayout)
            }
            Section("Camera and microphone") {
                Picker("Camera", selection: $model.viewerSettings.cameraMode) {
                    ForEach(DeviceMode.allCases) { Text($0.label).tag($0) }
                }
                Picker("Microphone", selection: $model.viewerSettings.micMode) {
                    ForEach(DeviceMode.allCases) { Text($0.label).tag($0) }
                }
                Toggle("Cancel echo from this Mac's speakers", isOn: $model.viewerSettings.echoCancellation)
                Text("Automatic turns this Mac's camera or microphone on only while an app on the other Mac is using them.")
                    .font(.footnote)
                    .foregroundStyle(.secondary)
            }
            Section("Keyboard") {
                Picker("Send ⌘Tab, ⌘Space and other system shortcuts", selection: $model.systemKeyMode) {
                    ForEach(SystemKeyMode.allCases) { Text($0.label).tag($0) }
                }
                if model.systemKeyMode != .never, !SystemKeyTap.isPermitted {
                    HStack {
                        Text("Needs Accessibility permission on this Mac.").font(.footnote).foregroundStyle(.secondary)
                        Spacer()
                        Button("Grant…") { model.requestAccessibility() }.controlSize(.small)
                    }
                }
            }
        }
        .formStyle(.grouped)
        .sheet(item: Binding(get: { pendingTarget.map(PendingTarget.init) }, set: { pendingTarget = $0?.target })) { pending in
            KeyPrompt(hostName: pending.target.displayName, key: $keyEntry) {
                let target = pending.target
                pendingTarget = nil
                model.connect(to: target, accessKey: keyEntry)
                keyEntry = ""
            } cancel: {
                pendingTarget = nil
                keyEntry = ""
            }
        }
    }

    private func connectManual() {
        let text = manualAddress.trimmingCharacters(in: .whitespaces)
        guard !text.isEmpty else { return }
        let parts = text.split(separator: ":")
        if parts.count == 2, let port = UInt16(parts[1]) {
            begin(.address(host: String(parts[0]), port: port))
        } else {
            begin(.address(host: text, port: RemoteMacService.defaultPort))
        }
    }

    private func begin(_ target: ViewerTarget) {
        if let saved = model.savedKey(for: target) {
            model.connect(to: target, accessKey: saved)
        } else {
            pendingTarget = target
        }
    }
}

private struct PendingTarget: Identifiable {
    let target: ViewerTarget
    var id: String { target.displayName }
}

private struct KeyPrompt: View {
    let hostName: String
    @Binding var key: String
    let connect: () -> Void
    let cancel: () -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            Text("Access key for “\(hostName)”").font(.headline)
            Text("Open RemoteMac on that Mac and choose Share This Mac to see its key. You only need to enter it once.")
                .font(.callout)
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
            TextField("XXXXX-XXXXX-XXXXX-XXXXX", text: $key)
                .font(.system(.body, design: .monospaced))
                .textFieldStyle(.roundedBorder)
                .onSubmit { if AccessKey.isValid(key) { connect() } }
            HStack {
                Spacer()
                Button("Cancel", role: .cancel, action: cancel).keyboardShortcut(.cancelAction)
                Button("Connect", action: connect)
                    .keyboardShortcut(.defaultAction)
                    .disabled(!AccessKey.isValid(key))
            }
        }
        .padding(20)
        .frame(width: 380)
    }
}

// MARK: - Share

private struct SharePane: View {
    @EnvironmentObject private var model: AppModel
    @State private var keyVisible = false
    @State private var confirmNewKey = false

    var body: some View {
        Form {
            Section {
                Toggle("Allow this Mac to be controlled", isOn: $model.hostEnabled)
                LabeledContent("Status") { Text(statusText).foregroundStyle(statusColor) }
                if model.connectedClient != nil {
                    if let s = model.hostStats, s.width > 0 {
                        LabeledContent("Stream") {
                            Text(String(format: "%d×%d · %.0f fps%@ · %.1f Mbps · encode %.1f ms", s.width, s.height, s.fps,
                                        s.lostFPS >= 0.5 ? String(format: " (%.0f lost)", s.lostFPS) : "", s.bitrateMbps, s.encodeMs))
                                .monospacedDigit()
                                .foregroundStyle(.secondary)
                        }
                        if s.displayHz > 0 {
                            LabeledContent("Display") {
                                Text(s.displayMadeForViewer ? "Made to fit the viewer · \(s.displayHz) Hz" : "This Mac's own · \(s.displayHz) Hz")
                                    .monospacedDigit()
                                    .foregroundStyle(.secondary)
                            }
                        }
                    }
                    Button("Disconnect Viewer") { model.disconnectClient() }
                }
            }
            Section("Access key") {
                HStack {
                    Text(keyVisible ? model.accessKey : "•••••-•••••-•••••-•••••")
                        .font(.system(.body, design: .monospaced))
                        .textSelection(.enabled)
                    Spacer()
                    Button(keyVisible ? "Hide" : "Show") { keyVisible.toggle() }
                    Button("Copy") {
                        NSPasteboard.general.clearContents()
                        NSPasteboard.general.setString(model.accessKey, forType: .string)
                    }
                }
                HStack {
                    Text("Anyone with this key can see and control this Mac.").font(.footnote).foregroundStyle(.secondary)
                    Spacer()
                    Button("New Key…") { confirmNewKey = true }.controlSize(.small)
                }
            }
            Section("Required permissions") {
                StatusRow(title: "Screen Recording", detail: "To capture the screen and system audio.", ok: model.screenRecordingGranted,
                          action: "Grant…") { model.requestScreenRecording() }
                StatusRow(title: "Accessibility", detail: "To apply the viewer's keyboard and mouse.", ok: model.accessibilityGranted,
                          action: "Grant…") { model.requestAccessibility() }
            }
            Section("Camera and microphone from the viewer") {
                StatusRow(title: "RemoteMac Camera", detail: cameraDetail, ok: model.cameraStatus == .installed,
                          action: model.cameraExtensionBundled ? "Install…" : nil) { model.installCamera() }
                StatusRow(title: "RemoteMac Microphone", detail: micDetail, ok: model.micDriverAvailable,
                          action: model.micDriverBundled ? "Install…" : nil) { model.installMicDriver() }
                Text("In Zoom, FaceTime or a browser on this Mac, pick “RemoteMac Camera” and “RemoteMac Microphone”. They carry the camera and microphone of whichever Mac is connected.")
                    .font(.footnote)
                    .foregroundStyle(.secondary)
            }
            Section("Options") {
                Toggle("Mute this Mac's speakers while someone is connected", isOn: $model.muteSpeakers)
                Toggle("Open RemoteMac at login", isOn: Binding(get: { model.launchAtLogin }, set: { model.setLaunchAtLogin($0) }))
            }
        }
        .formStyle(.grouped)
        .confirmationDialog("Create a new access key?", isPresented: $confirmNewKey) {
            Button("Create New Key", role: .destructive) { model.regenerateAccessKey() }
        } message: {
            Text("Macs that saved the current key will have to enter the new one. Any current viewer is disconnected.")
        }
    }

    private var statusText: String {
        switch model.hostStatus {
        case .off: return "Off"
        case .starting: return "Starting…"
        case let .listening(port):
            if let client = model.connectedClient { return "Controlled by \(client)" }
            if let message = model.lastHostMessage { return "Waiting · \(message)" }
            return "Waiting for a viewer · port \(port)"
        case let .failed(message): return message
        }
    }

    private var statusColor: Color {
        switch model.hostStatus {
        case .failed: return .red
        case .listening: return model.connectedClient != nil ? .green : .secondary
        default: return .secondary
        }
    }

    private var cameraDetail: String {
        switch model.cameraStatus {
        case .installed: return "Installed."
        case .needsApproval: return "Approve it in System Settings › General › Login Items & Extensions › Camera Extensions."
        case let .failed(message): return message
        case .notInstalled, .unknown:
            return model.cameraExtensionBundled ? "Lets apps on this Mac use the viewer's camera." : "Not included in this build (needs a signed build)."
        }
    }

    private var micDetail: String {
        if model.micDriverAvailable { return "Installed." }
        if let message = model.micDriverMessage { return message }
        if VirtualMic.isInstalledOnDisk { return "Installed, waiting for the audio system to load it…" }
        return model.micDriverBundled ? "Lets apps on this Mac use the viewer's microphone. Asks for an administrator password." : "Not included in this build."
    }
}

private struct StatusRow: View {
    let title: String
    let detail: String
    let ok: Bool
    let action: String?
    let perform: () -> Void

    var body: some View {
        HStack(alignment: .firstTextBaseline, spacing: 10) {
            Image(systemName: ok ? "checkmark.circle.fill" : "exclamationmark.circle")
                .foregroundStyle(ok ? Color.green : Color.orange)
            VStack(alignment: .leading, spacing: 2) {
                Text(title)
                Text(detail).font(.footnote).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
            }
            Spacer()
            if !ok, let action {
                Button(action, action: perform)
            }
        }
    }
}
