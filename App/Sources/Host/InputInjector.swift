import AppKit
import CoreGraphics
import Foundation
import IOKit.pwr_mgt
import RemoteMacKit

/// Turns the viewer's input events into real HID-level events on this Mac.
/// Requires the Accessibility permission. Use from one queue.
final class InputInjector {
    private let source = CGEventSource(stateID: .hidSystemState)
    private var bounds = CGDisplayBounds(CGMainDisplayID())
    private var buttonsDown: Set<UInt8> = []
    private var flags: CGEventFlags = []
    private var lastPoint: CGPoint
    private var scrollRemainderX: Double = 0
    private var scrollRemainderY: Double = 0
    private var lastActivityDeclared: Double = 0
    private var activityAssertion: IOPMAssertionID = 0

    init() {
        source?.userData = InjectedInput.marker // lets a viewer on this same Mac recognise our events
        lastPoint = CGPoint(x: bounds.midX, y: bounds.midY)
        // Don't let the events we post be throttled by the "local hardware was just used" filter.
        source?.localEventsSuppressionInterval = 0
    }

    static var isTrusted: Bool { CGPreflightPostEventAccess() }

    func setDisplayBounds(_ b: CGRect) { bounds = b }

    private func point(_ x: Float, _ y: Float) -> CGPoint {
        let px = bounds.minX + CGFloat(min(max(x, 0), 1)) * bounds.width
        let py = bounds.minY + CGFloat(min(max(y, 0), 1)) * bounds.height
        return CGPoint(x: min(px, bounds.maxX - 1), y: min(py, bounds.maxY - 1))
    }

    func handle(_ event: InputEvent) {
        declareActivity()
        switch event {
        case let .mouseMove(x, y, dx, dy):
            let p = point(x, y)
            let type: CGEventType
            let button: CGMouseButton
            if buttonsDown.contains(0) {
                type = .leftMouseDragged
                button = .left
            } else if buttonsDown.contains(1) {
                type = .rightMouseDragged
                button = .right
            } else if let other = buttonsDown.first {
                type = .otherMouseDragged
                button = CGMouseButton(rawValue: UInt32(other)) ?? .center
            } else {
                type = .mouseMoved
                button = .left
            }
            guard let e = CGEvent(mouseEventSource: source, mouseType: type, mouseCursorPosition: p, mouseButton: button) else { return }
            e.setIntegerValueField(.mouseEventDeltaX, value: Int64(dx.rounded()))
            e.setIntegerValueField(.mouseEventDeltaY, value: Int64(dy.rounded()))
            e.flags = flags
            e.post(tap: .cghidEventTap)
            lastPoint = p

        case let .mouseButton(button, down, x, y, clickCount, modifiers):
            let p = point(x, y)
            flags = CGEventFlags(rawValue: UInt64(modifiers))
            let type: CGEventType
            let cgButton: CGMouseButton
            switch button {
            case 0:
                type = down ? .leftMouseDown : .leftMouseUp
                cgButton = .left
            case 1:
                type = down ? .rightMouseDown : .rightMouseUp
                cgButton = .right
            default:
                type = down ? .otherMouseDown : .otherMouseUp
                cgButton = CGMouseButton(rawValue: UInt32(button)) ?? .center
            }
            if down { buttonsDown.insert(button) } else { buttonsDown.remove(button) }
            guard let e = CGEvent(mouseEventSource: source, mouseType: type, mouseCursorPosition: p, mouseButton: cgButton) else { return }
            e.setIntegerValueField(.mouseEventClickState, value: Int64(max(1, clickCount)))
            if button > 1 { e.setIntegerValueField(.mouseEventButtonNumber, value: Int64(button)) }
            e.flags = flags
            e.post(tap: .cghidEventTap)
            lastPoint = p

        case let .scroll(dx, dy, phase, momentumPhase, continuous, x, y, modifiers):
            flags = CGEventFlags(rawValue: UInt64(modifiers))
            let p = point(x, y)
            if continuous {
                // Trackpad / Magic Mouse: pixel deltas with gesture + momentum phases, so the
                // host app scrolls with the same inertia and rubber-banding as it would locally.
                let totalX = Double(dx) + scrollRemainderX
                let totalY = Double(dy) + scrollRemainderY
                let ix = totalX.rounded(.towardZero), iy = totalY.rounded(.towardZero)
                scrollRemainderX = totalX - ix
                scrollRemainderY = totalY - iy
                guard let e = CGEvent(scrollWheelEvent2Source: source, units: .pixel, wheelCount: 2, wheel1: Int32(iy), wheel2: Int32(ix), wheel3: 0) else { return }
                e.setIntegerValueField(.scrollWheelEventIsContinuous, value: 1)
                e.setIntegerValueField(.scrollWheelEventPointDeltaAxis1, value: Int64(iy))
                e.setIntegerValueField(.scrollWheelEventPointDeltaAxis2, value: Int64(ix))
                e.setDoubleValueField(.scrollWheelEventFixedPtDeltaAxis1, value: Double(dy))
                e.setDoubleValueField(.scrollWheelEventFixedPtDeltaAxis2, value: Double(dx))
                e.setIntegerValueField(.scrollWheelEventScrollPhase, value: Int64(phase))
                e.setIntegerValueField(.scrollWheelEventMomentumPhase, value: Int64(momentumPhase))
                e.location = p
                e.flags = flags
                e.post(tap: .cghidEventTap)
                if phase == 4 || phase == 8 || momentumPhase == 3 { // ended / cancelled / momentum end
                    scrollRemainderX = 0
                    scrollRemainderY = 0
                }
            } else {
                // Classic wheel: deltas are in lines.
                guard let e = CGEvent(scrollWheelEvent2Source: source, units: .line, wheelCount: 2,
                                      wheel1: Int32(dy.rounded(.awayFromZero)), wheel2: Int32(dx.rounded(.awayFromZero)), wheel3: 0) else { return }
                e.location = p
                e.flags = flags
                e.post(tap: .cghidEventTap)
            }

        case let .key(code, down, isRepeat, modifiers):
            flags = CGEventFlags(rawValue: UInt64(modifiers))
            guard let e = CGEvent(keyboardEventSource: source, virtualKey: CGKeyCode(code), keyDown: down) else { return }
            if isRepeat { e.setIntegerValueField(.keyboardEventAutorepeat, value: 1) }
            e.flags = flags
            e.post(tap: .cghidEventTap)

        case let .flagsChanged(code, modifiers):
            let newFlags = CGEventFlags(rawValue: UInt64(modifiers))
            let down = InputInjector.modifierIsDown(keyCode: code, flags: newFlags)
            flags = newFlags
            guard let e = CGEvent(keyboardEventSource: source, virtualKey: CGKeyCode(code), keyDown: down) else { return }
            e.type = .flagsChanged
            e.flags = flags
            e.post(tap: .cghidEventTap)

        case .magnify:
            break // no public way to synthesise trackpad gestures
        }
    }

    /// Release anything still held when the viewer disconnects, so the host isn't left with a
    /// stuck Shift key or a drag in progress.
    func releaseAll() {
        for button in buttonsDown {
            let type: CGEventType = button == 0 ? .leftMouseUp : (button == 1 ? .rightMouseUp : .otherMouseUp)
            let cgButton: CGMouseButton = button == 0 ? .left : (button == 1 ? .right : (CGMouseButton(rawValue: UInt32(button)) ?? .center))
            CGEvent(mouseEventSource: source, mouseType: type, mouseCursorPosition: lastPoint, mouseButton: cgButton)?.post(tap: .cghidEventTap)
        }
        buttonsDown.removeAll()
        let modifierKeys: [(CGKeyCode, CGEventFlags)] = [(55, .maskCommand), (54, .maskCommand), (56, .maskShift), (60, .maskShift),
                                                         (58, .maskAlternate), (61, .maskAlternate), (59, .maskControl), (62, .maskControl), (63, .maskSecondaryFn)]
        for (code, mask) in modifierKeys where flags.contains(mask) {
            if let e = CGEvent(keyboardEventSource: source, virtualKey: code, keyDown: false) {
                e.type = .flagsChanged
                e.flags = []
                e.post(tap: .cghidEventTap)
            }
        }
        flags = []
    }

    private static func modifierIsDown(keyCode: UInt16, flags: CGEventFlags) -> Bool {
        switch keyCode {
        case 55, 54: return flags.contains(.maskCommand)
        case 56, 60: return flags.contains(.maskShift)
        case 58, 61: return flags.contains(.maskAlternate)
        case 59, 62: return flags.contains(.maskControl)
        case 63: return flags.contains(.maskSecondaryFn)
        case 57: return flags.contains(.maskAlphaShift)
        default: return false
        }
    }

    /// Remote input counts as user activity: wake the display and keep it from idling off.
    /// Wake the display (if it is asleep) as a key press would. Called when a viewer connects.
    func wakeDisplay() {
        lastActivityDeclared = 0
        declareActivity()
    }

    private func declareActivity() {
        let now = Clock.now()
        guard now - lastActivityDeclared > 5 else { return }
        lastActivityDeclared = now
        IOPMAssertionDeclareUserActivity("RemoteMac remote input" as CFString, kIOPMUserActiveLocal, &activityAssertion)
    }
}

/// Watches the system cursor and reports shape changes, so the viewer can draw the pointer
/// locally (no network latency on pointer motion) with the correct image.
final class CursorMonitor {
    private typealias SeedFunction = @convention(c) () -> Int32
    private var timer: Timer?
    private var lastSeed: Int32 = -1
    private var lastID: UInt64 = 0
    private var sentIDs: Set<UInt64> = []
    private let seed: SeedFunction?

    /// Called on the main thread.
    var onShape: ((CursorShape) -> Void)?

    init() {
        // The window server bumps this counter whenever the cursor image changes. It is a cheap
        // way to avoid re-reading the image 60×/s. If the symbol ever disappears we just poll.
        if let sym = dlsym(dlopen(nil, RTLD_NOW), "CGSCurrentCursorSeed") {
            seed = unsafeBitCast(sym, to: SeedFunction.self)
        } else {
            seed = nil
        }
    }

    /// Whether the system still lets us read the cursor image at all.
    static var isSupported: Bool { NSCursor.currentSystem != nil }

    func start() {
        stop()
        sentIDs.removeAll()
        lastSeed = -1
        lastID = 0
        let t = Timer(timeInterval: seed != nil ? 1.0 / 60 : 1.0 / 15, repeats: true) { [weak self] _ in self?.poll() }
        RunLoop.main.add(t, forMode: .common)
        timer = t
        poll()
    }

    func stop() {
        timer?.invalidate()
        timer = nil
    }

    private func poll() {
        if let seed {
            let s = seed()
            if s == lastSeed { return }
            lastSeed = s
        }
        guard let cursor = NSCursor.currentSystem else { return }
        let image = cursor.image
        // Prefer the 2× representation: sharp on Retina viewers, still small.
        let reps = image.representations.compactMap { $0 as? NSBitmapImageRep }
        let targetWidth = Int(image.size.width * 2)
        let rep = reps.min { abs($0.pixelsWide - targetWidth) < abs($1.pixelsWide - targetWidth) }
        guard let png = rep?.representation(using: .png, properties: [:]) ?? image.tiffRepresentation.flatMap({ NSBitmapImageRep(data: $0)?.representation(using: .png, properties: [:]) }) else { return }
        var hash: UInt64 = 14_695_981_039_346_656_037 // FNV-1a
        for byte in png { hash = (hash ^ UInt64(byte)) &* 1_099_511_628_211 }
        hash ^= UInt64(bitPattern: Int64(cursor.hotSpot.x * 16)) &* 31 &+ UInt64(bitPattern: Int64(cursor.hotSpot.y * 16))
        guard hash != lastID else { return }
        lastID = hash
        let first = sentIDs.insert(hash).inserted
        onShape?(CursorShape(id: hash, hotX: Float(cursor.hotSpot.x), hotY: Float(cursor.hotSpot.y),
                             width: Float(image.size.width), height: Float(image.size.height), png: first ? png : Data()))
    }
}
