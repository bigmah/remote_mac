import AppKit

/// Plain-text clipboard sync between the two Macs. Main thread only.
final class ClipboardSync {
    private var timer: Timer?
    private var changeCount = NSPasteboard.general.changeCount
    private var lastApplied: String?
    private var lastSent: String?

    func start(onLocalCopy: @escaping (String) -> Void) {
        stop()
        changeCount = NSPasteboard.general.changeCount
        let t = Timer(timeInterval: 0.4, repeats: true) { [weak self] _ in
            guard let self else { return }
            let pb = NSPasteboard.general
            guard pb.changeCount != self.changeCount else { return }
            self.changeCount = pb.changeCount
            // Skip what the other side just gave us (and what we already sent) so the two ends never ping-pong.
            guard let text = pb.string(forType: .string), text != self.lastApplied, text != self.lastSent, text.utf8.count < 1_000_000 else { return }
            self.lastSent = text
            onLocalCopy(text)
        }
        RunLoop.main.add(t, forMode: .common)
        timer = t
    }

    func stop() {
        timer?.invalidate()
        timer = nil
    }

    /// Put text that was copied on the other Mac onto this one's clipboard.
    func apply(_ text: String) {
        guard text != NSPasteboard.general.string(forType: .string) else { return }
        lastApplied = text
        let pb = NSPasteboard.general
        pb.clearContents()
        pb.setString(text, forType: .string)
        changeCount = pb.changeCount
    }
}
