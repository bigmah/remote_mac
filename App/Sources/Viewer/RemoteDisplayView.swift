import AppKit
import AVFoundation
import Combine
import RemoteMacKit

enum SystemKeyMode: String, CaseIterable, Identifiable {
    case fullScreenOnly, always, never
    var id: String { rawValue }
    var label: String {
        switch self {
        case .fullScreenOnly: return "In Full Screen"
        case .always: return "Always"
        case .never: return "Never"
        }
    }
}

/// Shows the remote screen and turns local mouse / keyboard activity into input for the host.
/// What the view's display link calls on every refresh. (A link holds on to its target; this way it
/// holds on to nothing that matters.)
private final class RefreshTarget: NSObject {
    private weak var session: ViewerSession?
    init(_ session: ViewerSession) { self.session = session }

    @objc func refreshed(_ link: CADisplayLink) {
        session?.displayRefreshed(timestamp: link.timestamp, target: link.targetTimestamp)
    }
}

final class RemoteDisplayView: NSView {
    private let session: ViewerSession
    private var videoRect = CGRect.zero
    private var remoteCursor: NSCursor? = .arrow
    private var hideLocalCursor = false
    private var trackingArea: NSTrackingArea?
    private var keyMonitor: Any?
    private var resizeDebounce: DispatchWorkItem?
    private var cancellables: Set<AnyCancellable> = []
    private var streamAspect: CGFloat = 16.0 / 9.0
    private var streamPixels = CGSize.zero
    private var didConnect = false
    private var modifierFlags: NSEvent.ModifierFlags = []
    private var systemKeyTap: SystemKeyTap?
    private var refreshLink: CADisplayLink?
    var systemKeyMode: SystemKeyMode = .fullScreenOnly { didSet { updateSystemKeyTap() } }

    private static let transparentCursor: NSCursor = {
        let image = NSImage(size: NSSize(width: 1, height: 1))
        return NSCursor(image: image, hotSpot: .zero)
    }()

    init(session: ViewerSession) {
        self.session = session
        super.init(frame: NSRect(x: 0, y: 0, width: 1280, height: 720))
        wantsLayer = true
        layer?.backgroundColor = NSColor.black.cgColor
        layer?.masksToBounds = true
        layer?.addSublayer(session.displayLayer)

        session.onCursor = { [weak self] cursor in
            guard let self else { return }
            self.hideLocalCursor = cursor == nil
            if let cursor { self.remoteCursor = cursor }
            self.window?.invalidateCursorRects(for: self)
            // Cursor rects only re-evaluate on the next mouse move; apply now if we are under the pointer.
            if self.pointerIsInside { (self.hideLocalCursor ? RemoteDisplayView.transparentCursor : (self.remoteCursor ?? .arrow)).set() }
        }
        session.$streamInfo.receive(on: DispatchQueue.main).sink { [weak self] info in
            guard let self, let info, info.width > 0, info.height > 0 else { return }
            // Shape of the remote *display*, not of the stream: the stream's pixel size follows this window
            // (and is rounded to even numbers), so sizing the window from it would chase its own tail.
            let aspect = info.displayPointsWidth > 0 && info.displayPointsHeight > 0
                ? CGFloat(info.displayPointsWidth) / CGFloat(info.displayPointsHeight)
                : CGFloat(info.width) / CGFloat(info.height)
            self.streamPixels = CGSize(width: CGFloat(info.width), height: CGFloat(info.height))
            if abs(aspect - self.streamAspect) > 0.001 {
                self.streamAspect = aspect
                self.fitWindowToStream()
            }
            self.layoutVideo()
        }.store(in: &cancellables)
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError("init(coder:) has not been implemented") }

    deinit {
        refreshLink?.invalidate()
        if let keyMonitor { NSEvent.removeMonitor(keyMonitor) }
        systemKeyTap?.stop()
    }

    // MARK: Layout

    override var isFlipped: Bool { false }
    override var acceptsFirstResponder: Bool { true }
    override func acceptsFirstMouse(for event: NSEvent?) -> Bool { true }
    override var isOpaque: Bool { true }

    private var pointerIsInside: Bool {
        guard let window else { return false }
        return videoRect.contains(convert(window.mouseLocationOutsideOfEventStream, from: nil)) && window.isKeyWindow
    }

    override func layout() {
        super.layout()
        layoutVideo()
        scheduleViewportUpdate()
    }

    private func layoutVideo() {
        guard bounds.width > 0, bounds.height > 0 else { return }
        var rect = bounds
        if bounds.width / bounds.height > streamAspect {
            rect.size.width = (bounds.height * streamAspect).rounded()
            rect.origin.x = ((bounds.width - rect.width) / 2).rounded()
        } else {
            rect.size.height = (bounds.width / streamAspect).rounded()
            rect.origin.y = ((bounds.height - rect.height) / 2).rounded()
        }
        // The host rounds the stream to even pixel counts, so it can come out a pixel or two off the space
        // we have. Stretching a picture by a pixel resamples all of it and softens every glyph: show it
        // pixel for pixel instead, centred on whole device pixels.
        let scale = window?.backingScaleFactor ?? NSScreen.main?.backingScaleFactor ?? 2
        let exact = CGSize(width: streamPixels.width / scale, height: streamPixels.height / scale)
        if exact.width > 0, exact.height > 0, abs(exact.width - rect.width) * scale <= 4, abs(exact.height - rect.height) * scale <= 4 {
            rect.origin.x += ((rect.width - exact.width) * scale / 2).rounded(.down) / scale
            rect.origin.y += ((rect.height - exact.height) * scale / 2).rounded(.down) / scale
            rect.size = exact
        }
        guard rect != videoRect || session.displayLayer.frame != rect else { return }
        videoRect = rect
        CATransaction.begin()
        CATransaction.setDisableActions(true) // no implicit animation: the picture must track the window exactly
        session.displayLayer.frame = rect
        CATransaction.commit()
        window?.invalidateCursorRects(for: self)
    }

    /// Pixels available for the stream, at this display's backing scale.
    private var viewportPixels: CGSize {
        let scale = window?.backingScaleFactor ?? NSScreen.main?.backingScaleFactor ?? 2
        return CGSize(width: bounds.width * scale, height: bounds.height * scale)
    }

    /// How many frames per second the screen this window is on can show (120 on a ProMotion display).
    private var displayFPS: Int {
        let fps = (window?.screen ?? NSScreen.main)?.maximumFramesPerSecond ?? 60
        return fps > 0 ? fps : 60
    }

    /// The link is to tell of every refresh the screen makes, not of as many as the system thinks a view
    /// might like to draw at (which on a ProMotion display can be fewer).
    private func followEveryRefresh() {
        let fps = Float(displayFPS)
        refreshLink?.preferredFrameRateRange = CAFrameRateRange(minimum: fps, maximum: fps, preferred: fps)
    }

    /// Pixels per point on the screen this window is on (2 on a Retina display).
    private var backingScale: Int {
        Int((window?.backingScaleFactor ?? NSScreen.main?.backingScaleFactor ?? 2).rounded())
    }

    private func scheduleViewportUpdate() {
        guard window != nil, bounds.width > 32, bounds.height > 32 else { return }
        if !didConnect {
            // First real size: connect now, so the host streams at the right resolution from frame one.
            didConnect = true
            session.connect(viewportPixels: viewportPixels, displayFPS: displayFPS, scale: backingScale)
            return
        }
        resizeDebounce?.cancel()
        let work = DispatchWorkItem { [weak self] in
            guard let self else { return }
            self.session.updateViewport(pixels: self.viewportPixels, displayFPS: self.displayFPS, scale: self.backingScale)
        }
        resizeDebounce = work
        // While a live resize is in progress don't rebuild the remote encoder on every step.
        DispatchQueue.main.asyncAfter(deadline: .now() + (inLiveResize ? 0.35 : 0.15), execute: work)
    }

    override func viewDidEndLiveResize() {
        super.viewDidEndLiveResize()
        scheduleViewportUpdate()
    }

    /// Snap the window to the remote display's shape so there are no black bars when windowed.
    private func fitWindowToStream() {
        guard let window, !window.styleMask.contains(.fullScreen) else { return }
        let content = window.contentLayoutRect.size
        guard content.width > 0, content.height > 0 else { return }
        let chromeHeight = window.frame.height - content.height
        var newContent = CGSize(width: content.width, height: (content.width / streamAspect).rounded())
        if let visible = window.screen?.visibleFrame {
            let maxH = visible.height - chromeHeight
            if newContent.height > maxH {
                newContent.height = maxH
                newContent.width = (maxH * streamAspect).rounded()
            }
        }
        // A display made to fit this window already has its shape, give or take the rounding to whole
        // points: leave the window alone rather than nudge it a point and have the host follow.
        guard abs(newContent.width - content.width) >= 2 || abs(newContent.height - content.height) >= 2 else { return }
        var frame = window.frame
        let newHeight = newContent.height + chromeHeight
        frame.origin.y += frame.height - newHeight
        frame.size = CGSize(width: newContent.width, height: newHeight)
        window.setFrame(frame, display: true, animate: false)
    }

    override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        if let keyMonitor {
            NSEvent.removeMonitor(keyMonitor)
            self.keyMonitor = nil
        }
        NotificationCenter.default.removeObserver(self)
        // Frames are put up in step with the refreshes of whichever screen this view is on; the link
        // follows the window from screen to screen by itself.
        refreshLink?.invalidate()
        refreshLink = nil
        guard let window else {
            systemKeyTap?.stop()
            return
        }
        let link = displayLink(target: RefreshTarget(session), selector: #selector(RefreshTarget.refreshed(_:)))
        link.add(to: .main, forMode: .common)
        refreshLink = link
        followEveryRefresh()
        window.acceptsMouseMovedEvents = true
        window.makeFirstResponder(self)
        // Everything the app would otherwise act on (⌘Q, ⌘W, ⌘H, menu shortcuts…) goes to the
        // remote Mac while this view has keyboard focus.
        keyMonitor = NSEvent.addLocalMonitorForEvents(matching: [.keyDown, .keyUp, .flagsChanged]) { [weak self] event in
            guard let self, let window = self.window, event.window === window, window.isKeyWindow, window.firstResponder === self,
                  self.session.state == .connected, self.session.sendsInput, !InjectedInput.isOurs(event.cgEvent) else { return event }
            self.forwardKey(event)
            return nil
        }
        let center = NotificationCenter.default
        for name in [NSWindow.didBecomeKeyNotification, NSWindow.didResignKeyNotification, NSWindow.didEnterFullScreenNotification, NSWindow.didExitFullScreenNotification] {
            center.addObserver(self, selector: #selector(windowStateChanged), name: name, object: window)
        }
        // Moving to another screen can change both the pixel density and the refresh rate.
        for name in [NSWindow.didChangeBackingPropertiesNotification, NSWindow.didChangeScreenNotification] {
            center.addObserver(self, selector: #selector(windowStateChanged), name: name, object: window)
        }
        scheduleViewportUpdate()
        updateSystemKeyTap()
    }

    @objc private func windowStateChanged(_ note: Notification) {
        if note.name == NSWindow.didResignKeyNotification { releaseModifiers() }
        if note.name == NSWindow.didChangeBackingPropertiesNotification || note.name == NSWindow.didChangeScreenNotification {
            followEveryRefresh()
            needsLayout = true // the pixel-exact placement depends on the backing scale
            scheduleViewportUpdate()
        }
        updateSystemKeyTap()
    }

    // MARK: Cursor

    override func resetCursorRects() {
        let cursor = hideLocalCursor ? RemoteDisplayView.transparentCursor : (remoteCursor ?? .arrow)
        addCursorRect(videoRect, cursor: cursor)
    }

    override func updateTrackingAreas() {
        super.updateTrackingAreas()
        if let trackingArea { removeTrackingArea(trackingArea) }
        let area = NSTrackingArea(rect: .zero, options: [.mouseMoved, .activeInKeyWindow, .inVisibleRect, .mouseEnteredAndExited], owner: self, userInfo: nil)
        addTrackingArea(area)
        trackingArea = area
    }

    // MARK: Pointer

    private func normalized(_ event: NSEvent) -> (Float, Float) {
        let p = convert(event.locationInWindow, from: nil)
        guard videoRect.width > 0, videoRect.height > 0 else { return (0, 0) }
        let x = (p.x - videoRect.minX) / videoRect.width
        let y = 1 - (p.y - videoRect.minY) / videoRect.height // remote origin is top-left
        return (Float(min(max(x, 0), 1)), Float(min(max(y, 0), 1)))
    }

    private func modifiers(_ event: NSEvent) -> UInt32 { UInt32(truncatingIfNeeded: event.modifierFlags.rawValue) }

    private func move(_ event: NSEvent) {
        guard !InjectedInput.isOurs(event.cgEvent) else { return }
        let (x, y) = normalized(event)
        session.send(.mouseMove(x: x, y: y, dx: Float(event.deltaX), dy: Float(event.deltaY)))
    }

    private func button(_ event: NSEvent, number: UInt8, down: Bool) {
        guard !InjectedInput.isOurs(event.cgEvent) else { return }
        if down { window?.makeFirstResponder(self) }
        let (x, y) = normalized(event)
        session.send(.mouseButton(button: number, down: down, x: x, y: y, clickCount: UInt8(clamping: event.clickCount), modifiers: modifiers(event)))
    }

    override func mouseMoved(with event: NSEvent) { move(event) }
    override func mouseDragged(with event: NSEvent) { move(event) }
    override func rightMouseDragged(with event: NSEvent) { move(event) }
    override func otherMouseDragged(with event: NSEvent) { move(event) }
    override func mouseDown(with event: NSEvent) { button(event, number: 0, down: true) }
    override func mouseUp(with event: NSEvent) { button(event, number: 0, down: false) }
    override func rightMouseDown(with event: NSEvent) { button(event, number: 1, down: true) }
    override func rightMouseUp(with event: NSEvent) { button(event, number: 1, down: false) }
    override func otherMouseDown(with event: NSEvent) { button(event, number: UInt8(clamping: event.buttonNumber), down: true) }
    override func otherMouseUp(with event: NSEvent) { button(event, number: UInt8(clamping: event.buttonNumber), down: false) }

    override func scrollWheel(with event: NSEvent) {
        let cg = event.cgEvent
        guard !InjectedInput.isOurs(cg) else { return }
        let (x, y) = normalized(event)
        // Use the Core Graphics phase values directly: they are what the host will post.
        let phase = UInt8(truncatingIfNeeded: cg?.getIntegerValueField(.scrollWheelEventScrollPhase) ?? 0)
        let momentum = UInt8(truncatingIfNeeded: cg?.getIntegerValueField(.scrollWheelEventMomentumPhase) ?? 0)
        session.send(.scroll(dx: Float(event.scrollingDeltaX), dy: Float(event.scrollingDeltaY), phase: phase, momentumPhase: momentum,
                             continuous: event.hasPreciseScrollingDeltas, x: x, y: y, modifiers: modifiers(event)))
    }

    override func magnify(with event: NSEvent) {
        session.send(.magnify(delta: Float(event.magnification), phase: UInt8(truncatingIfNeeded: event.phase.rawValue)))
    }

    // MARK: Keyboard

    private func forwardKey(_ event: NSEvent) {
        guard !InjectedInput.isOurs(event.cgEvent) else { return }
        switch event.type {
        case .keyDown:
            session.send(.key(code: event.keyCode, down: true, isRepeat: event.isARepeat, modifiers: modifiers(event)))
        case .keyUp:
            session.send(.key(code: event.keyCode, down: false, isRepeat: false, modifiers: modifiers(event)))
        case .flagsChanged:
            modifierFlags = event.modifierFlags
            session.send(.flagsChanged(code: event.keyCode, modifiers: modifiers(event)))
        default:
            break
        }
    }

    // Fallbacks in case an event reaches the responder chain without passing the monitor.
    override func keyDown(with event: NSEvent) { forwardKey(event) }
    override func keyUp(with event: NSEvent) { forwardKey(event) }
    override func flagsChanged(with event: NSEvent) { forwardKey(event) }

    /// When focus leaves the window mid-chord (e.g. ⌘Tab away), the key-up never arrives here.
    /// Tell the host the modifiers are up so it isn't left with a stuck ⌘.
    private func releaseModifiers() {
        let held = modifierFlags.intersection([.command, .shift, .option, .control, .function])
        guard !held.isEmpty else { return }
        modifierFlags = []
        let codes: [(NSEvent.ModifierFlags, UInt16)] = [(.command, 55), (.shift, 56), (.option, 58), (.control, 59), (.function, 63)]
        for (flag, code) in codes where held.contains(flag) {
            session.send(.flagsChanged(code: code, modifiers: 0))
        }
    }

    // MARK: System shortcuts (⌘Tab, ⌘Space, Mission Control…)

    private func updateSystemKeyTap() {
        guard let window else {
            systemKeyTap?.stop()
            return
        }
        let wanted: Bool
        switch systemKeyMode {
        case .never: wanted = false
        case .always: wanted = window.isKeyWindow
        case .fullScreenOnly: wanted = window.isKeyWindow && window.styleMask.contains(.fullScreen)
        }
        if wanted, session.state == .connected, session.sendsInput {
            if systemKeyTap == nil {
                systemKeyTap = SystemKeyTap { [weak self] event in self?.session.send(event) }
            }
            systemKeyTap?.start()
        } else {
            systemKeyTap?.stop()
        }
    }
}

/// Intercepts keyboard events before the system acts on them, so shortcuts macOS normally
/// keeps for itself (⌘Tab, ⌘Space, ⌃↑…) can be sent to the remote Mac instead.
/// Needs the Accessibility permission on this Mac; without it the tap simply isn't created.
final class SystemKeyTap {
    private var tap: CFMachPort?
    private var source: CFRunLoopSource?
    private let handler: (InputEvent) -> Void

    init(handler: @escaping (InputEvent) -> Void) {
        self.handler = handler
    }

    static var isPermitted: Bool { AXIsProcessTrusted() }

    var isRunning: Bool { tap != nil }

    func start() {
        guard tap == nil, SystemKeyTap.isPermitted else { return }
        let mask = (1 << CGEventType.keyDown.rawValue) | (1 << CGEventType.keyUp.rawValue) | (1 << CGEventType.flagsChanged.rawValue)
        let callback: CGEventTapCallBack = { _, type, event, refcon in
            guard let refcon else { return Unmanaged.passUnretained(event) }
            let me = Unmanaged<SystemKeyTap>.fromOpaque(refcon).takeUnretainedValue()
            if type == .tapDisabledByTimeout || type == .tapDisabledByUserInput {
                if let tap = me.tap { CGEvent.tapEnable(tap: tap, enable: true) }
                return Unmanaged.passUnretained(event)
            }
            if InjectedInput.isOurs(event) { return Unmanaged.passUnretained(event) }
            let code = UInt16(truncatingIfNeeded: event.getIntegerValueField(.keyboardEventKeycode))
            let flags = UInt32(truncatingIfNeeded: event.flags.rawValue)
            switch type {
            case .keyDown:
                me.handler(.key(code: code, down: true, isRepeat: event.getIntegerValueField(.keyboardEventAutorepeat) != 0, modifiers: flags))
            case .keyUp:
                me.handler(.key(code: code, down: false, isRepeat: false, modifiers: flags))
            case .flagsChanged:
                me.handler(.flagsChanged(code: code, modifiers: flags))
            default:
                return Unmanaged.passUnretained(event)
            }
            return nil // swallowed: the local system never sees it
        }
        guard let tap = CGEvent.tapCreate(tap: .cgSessionEventTap, place: .headInsertEventTap, options: .defaultTap, eventsOfInterest: CGEventMask(mask),
                                          callback: callback, userInfo: Unmanaged.passUnretained(self).toOpaque()) else { return }
        self.tap = tap
        source = CFMachPortCreateRunLoopSource(kCFAllocatorDefault, tap, 0)
        CFRunLoopAddSource(CFRunLoopGetMain(), source, .commonModes)
        CGEvent.tapEnable(tap: tap, enable: true)
    }

    func stop() {
        guard let tap else { return }
        CGEvent.tapEnable(tap: tap, enable: false)
        if let source { CFRunLoopRemoveSource(CFRunLoopGetMain(), source, .commonModes) }
        CFMachPortInvalidate(tap)
        self.tap = nil
        source = nil
    }
}
