import AppKit
import CoreGraphics
import Metal
import ObjectiveC
import RemoteMacKit

/// A display that exists only in software, made to measure for a viewer.
///
/// A Mac with no monitor attached still has one display as far as apps can tell: a stand-in the window
/// server makes up so there is somewhere to draw — 1920×1080, not Retina, 60 Hz. Streaming that can never
/// look or move better than it does. A display made here is as large and as sharp as the viewer's window
/// and refreshes as fast as the viewer's screen, so the desktop is rendered for the viewer in the first
/// place: pixel for pixel, at up to 120 frames a second.
///
/// This is CoreGraphics' own virtual display (the mechanism behind Sidecar and AirPlay displays). Its
/// classes are not in the public SDK, so they are looked up by name at run time and every step can come
/// back empty — in which case the session shows the host's own display, exactly as before.
///
/// Main thread only: the window server tells an app about its displays through the main run loop.
final class VirtualDisplay {
    typealias Shape = MatchedDisplayShape

    /// The largest picture a display here is ever asked to hold, in pixels. Fixed when the display is made.
    static let maxPixelsWide = 7680
    static let maxPixelsHigh = 4320
    /// Identifies displays made by this app (reported back by `CGDisplayVendorNumber`).
    static let vendorID: UInt32 = 0x524D // "RM"

    private typealias ModeInit = @convention(c) (AnyObject, Selector, UInt32, UInt32, Double) -> Unmanaged<AnyObject>?
    private typealias Apply = @convention(c) (AnyObject, Selector, AnyObject) -> Bool
    private static let modeInitSelector = NSSelectorFromString("initWithWidth:height:refreshRate:")
    private static let applySelector = NSSelectorFromString("applySettings:")

    private static var descriptorClass: NSObject.Type? { NSClassFromString("CGVirtualDisplayDescriptor") as? NSObject.Type }
    private static var settingsClass: NSObject.Type? { NSClassFromString("CGVirtualDisplaySettings") as? NSObject.Type }
    private static var displayClass: AnyClass? { NSClassFromString("CGVirtualDisplay") }
    private static var modeClass: AnyClass? { NSClassFromString("CGVirtualDisplayMode") }

    /// Whether this version of macOS still has what is needed, with the methods used here.
    static let isAvailable: Bool = {
        guard descriptorClass != nil, settingsClass != nil, let display = displayClass, let mode = modeClass else { return false }
        return class_getInstanceMethod(display, NSSelectorFromString("initWithDescriptor:")) != nil
            && class_getInstanceMethod(display, applySelector) != nil
            && class_getInstanceMethod(mode, modeInitSelector) != nil
    }()

    private let object: NSObject
    let displayID: CGDirectDisplayID
    private(set) var shape: Shape

    init?(shape: Shape, name: String = "RemoteMac Display") {
        guard VirtualDisplay.isAvailable, let descriptorClass = VirtualDisplay.descriptorClass, let displayClass = VirtualDisplay.displayClass else { return nil }
        // Nothing made here may outlive this call in an autorelease pool: the display exists for exactly
        // as long as its object does.
        let made: NSObject? = autoreleasepool {
            let descriptor = descriptorClass.init()
            descriptor.setValue(name, forKey: "name")
            descriptor.setValue(VirtualDisplay.maxPixelsWide, forKey: "maxPixelsWide")
            descriptor.setValue(VirtualDisplay.maxPixelsHigh, forKey: "maxPixelsHigh")
            // The system picks the mode a new display comes up in from how dense its pixels would be on a
            // panel of this size: at the 110 points per inch of an ordinary desktop it chooses Retina when
            // Retina is on offer. Claim a much larger or much smaller panel and it comes up at one pixel
            // per point, twice the size asked for, and has to be switched (a second or more).
            descriptor.setValue(NSValue(size: CGSize(width: Double(shape.pointsWide) * 25.4 / 110, height: Double(shape.pointsHigh) * 25.4 / 110)),
                                forKey: "sizeInMillimeters")
            descriptor.setValue(VirtualDisplay.vendorID, forKey: "vendorID")
            descriptor.setValue(1, forKey: "productID")
            descriptor.setValue(1, forKey: "serialNum")
            descriptor.setValue(DispatchQueue.main, forKey: "queue")
            let initSelector = NSSelectorFromString("initWithDescriptor:")
            guard let allocated = (displayClass as AnyObject).perform(NSSelectorFromString("alloc"))?.takeUnretainedValue() else { return nil }
            return allocated.perform(initSelector, with: descriptor)?.takeRetainedValue() as? NSObject
        }
        guard let made else { return nil }
        object = made
        self.shape = shape
        displayID = (made.value(forKey: "displayID") as? NSNumber)?.uint32Value ?? 0
        guard displayID != 0, VirtualDisplay.apply(shape, to: made) else { return nil }
    }

    /// Give the display a new size, sharpness or refresh rate. It stays the same display (same ID, same
    /// place in the arrangement); windows on it are moved to fit by the system, as when a monitor's
    /// resolution is changed in System Settings.
    func apply(_ newShape: Shape) -> Bool {
        guard VirtualDisplay.apply(newShape, to: object) else { return false }
        shape = newShape
        return true
    }

    private static func apply(_ shape: Shape, to display: NSObject) -> Bool {
        guard shape.pixelsWide <= maxPixelsWide, shape.pixelsHigh <= maxPixelsHigh, shape.pointsWide >= 320, shape.pointsHigh >= 200,
              let settingsClass, let modeClass,
              let makeIMP = class_getMethodImplementation(modeClass, modeInitSelector),
              let applyIMP = class_getMethodImplementation(type(of: display), applySelector) else { return false }
        return autoreleasepool {
            let makeMode = unsafeBitCast(makeIMP, to: ModeInit.self)
            // The first mode is the one the display comes up in. 60 Hz is offered as well so that the
            // system has something conventional to fall back to.
            var modes: [AnyObject] = []
            for rate in shape.refreshRate > 60 ? [shape.refreshRate, 60] : [shape.refreshRate] {
                guard let allocated = (modeClass as AnyObject).perform(NSSelectorFromString("alloc"))?.takeUnretainedValue(),
                      let mode = makeMode(allocated, modeInitSelector, UInt32(shape.pointsWide), UInt32(shape.pointsHigh), Double(rate))?.takeRetainedValue() else { return false }
                modes.append(mode)
            }
            let settings = settingsClass.init()
            settings.setValue(shape.hiDPI ? 1 : 0, forKey: "hiDPI")
            settings.setValue(modes, forKey: "modes")
            return unsafeBitCast(applyIMP, to: Apply.self)(display, applySelector, settings)
        }
    }

    /// Whether the display is there with the size and sharpness asked for. (The refresh rate is worth
    /// having but not worth giving the display up for.)
    var hasWantedSize: Bool {
        guard CGDisplayIsOnline(displayID) != 0, let mode = CGDisplayCopyDisplayMode(displayID) else { return false }
        return mode.width == shape.pointsWide && mode.height == shape.pointsHigh && mode.pixelWidth == shape.pixelsWide
    }

    /// Whether the display has come up in exactly the mode asked for.
    var isSettled: Bool {
        guard hasWantedSize, let mode = CGDisplayCopyDisplayMode(displayID) else { return false }
        return abs(mode.refreshRate - Double(shape.refreshRate)) < 1
    }

    /// Switch to the mode asked for, if the system chose another of the ones on offer (the plain,
    /// non-Retina variant of the same size, or 60 Hz). False if that mode isn't on offer (yet).
    func selectWantedMode() -> Bool {
        let options = [kCGDisplayShowDuplicateLowResolutionModes: true] as CFDictionary
        guard CGDisplayIsOnline(displayID) != 0, let modes = CGDisplayCopyAllDisplayModes(displayID, options) as? [CGDisplayMode],
              let wanted = modes.first(where: {
                  $0.width == shape.pointsWide && $0.height == shape.pointsHigh && $0.pixelWidth == shape.pixelsWide
                      && abs($0.refreshRate - Double(shape.refreshRate)) < 1
              }) else { return false }
        var config: CGDisplayConfigRef?
        guard CGBeginDisplayConfiguration(&config) == .success else { return false }
        CGConfigureDisplayWithDisplayMode(config, displayID, wanted, nil)
        return CGCompleteDisplayConfiguration(config, .forAppOnly) == .success
    }
}

/// Decides which display a viewer is shown, and owns the one made for it. Main thread only.
@MainActor
final class HostDisplayManager {
    static let shared = HostDisplayManager()

    /// Testing: leave the other displays alone (the display made for the viewer becomes an extra,
    /// empty desktop beside them) instead of making them mirror it. A Mac whose screens are in use by
    /// the person running the test should not have them taken over.
    var leavesOtherDisplaysAlone = ProcessInfo.processInfo.environment["REMOTEMAC_DISPLAY_EXTEND"] != nil

    /// On a Mac with monitors of its own, how long the display is kept after its viewer leaves, so that
    /// reconnecting straight away finds every window where it was. (A Mac with no monitor keeps it for as
    /// long as it is being shared: nobody is there to miss the stand-in, and the desktop is not rearranged
    /// at the start and end of every session.)
    private static let lingerSeconds = 20.0
    private static let unknownVendor: UInt32 = 0x756E_6B6E // 'unkn': what a display with no monitor behind it reports

    private var display: VirtualDisplay?
    /// Sessions being shown the display. (One at a time, but the one leaving and the one arriving overlap.)
    private var users: Set<UUID> = []
    private var mirrored: [CGDirectDisplayID] = []
    private var removal: DispatchWorkItem?
    private var review: DispatchWorkItem?
    private var watching = false
    private var sharing = true

    /// The display currently made for a viewer, readable from any thread (0 = none).
    nonisolated static var currentID: CGDirectDisplayID { idLock.withLock { _currentID } }
    private nonisolated static let idLock = UnfairLock()
    private nonisolated(unsafe) static var _currentID: CGDirectDisplayID = 0

    private func setCurrent(_ d: VirtualDisplay?) {
        display = d
        HostDisplayManager.idLock.withLock { HostDisplayManager._currentID = d?.displayID ?? 0 }
    }

    // MARK: What the host has

    private static func onlineDisplays() -> [CGDirectDisplayID] {
        var ids = [CGDirectDisplayID](repeating: 0, count: 32)
        var count: UInt32 = 0
        guard CGGetOnlineDisplayList(UInt32(ids.count), &ids, &count) == .success else { return [] }
        return Array(ids.prefix(Int(count)))
    }

    private var otherDisplays: [CGDirectDisplayID] {
        HostDisplayManager.onlineDisplays().filter { $0 != display?.displayID }
    }

    private static func describe(_ id: CGDirectDisplayID) -> String {
        let mode = CGDisplayCopyDisplayMode(id)
        return String(format: "%u[%@%@vendor 0x%x model 0x%x %dx%d pt %dx%d px %.0f Hz]", id, CGDisplayIsBuiltin(id) != 0 ? "built-in " : "",
                      CGDisplayIsMain(id) != 0 ? "main " : "", CGDisplayVendorNumber(id), CGDisplayModelNumber(id), mode?.width ?? 0, mode?.height ?? 0,
                      mode?.pixelWidth ?? 0, mode?.pixelHeight ?? 0, mode?.refreshRate ?? 0)
    }

    private static func describe(_ ids: [CGDirectDisplayID]) -> String {
        ids.isEmpty ? "no display" : ids.map(describe).joined(separator: ", ")
    }

    /// Whether this Mac has a monitor of its own, as opposed to only the stand-in display the system
    /// makes up when there is none. `others` are the displays online apart from one made here.
    private static func hasOwnMonitor(among others: [CGDirectDisplayID]) -> Bool {
        if others.isEmpty { return false }
        if others.contains(where: { CGDisplayIsBuiltin($0) != 0 }) { return true }
        // The stand-in has no monitor behind it to name.
        let anonymous = others.filter { CGDisplayVendorNumber($0) == 0 || CGDisplayVendorNumber($0) == unknownVendor }
        if anonymous.count == others.count { return false }
        // Or the graphics hardware itself says nothing is plugged in, and there is only the one display.
        if others.count == 1, MTLCreateSystemDefaultDevice()?.isHeadless == true { return false }
        return true
    }

    // MARK: Sessions

    /// Get the display for a viewer ready and return it, or nil to show the host's own main display.
    /// Called when a session starts and whenever its viewer asks for something different.
    ///
    /// `willSwitch` is called first if the desktop is about to move from one display to another — one
    /// being made, or one no longer wanted being removed. With no monitor attached the two are never
    /// there together (the system's stand-in goes when a display appears and only returns once it has
    /// gone), so a capture cannot be pointed from one to the other: it has to stop, and start again after.
    func prepare(for request: VideoRequest, session: UUID, willSwitch: () async -> Void = {}) async -> CGDirectDisplayID? {
        let began = Clock.now()
        let others = otherDisplays
        let wanted: Bool
        switch request.display {
        case .hostsOwn: wanted = false
        case .matched: wanted = true
        case .automatic: wanted = !HostDisplayManager.hasOwnMonitor(among: others)
        }
        guard wanted, VirtualDisplay.isAvailable, let shape = VirtualDisplay.Shape(fitting: request, maxPixelsWide: VirtualDisplay.maxPixelsWide, maxPixelsHigh: VirtualDisplay.maxPixelsHigh) else {
            Log.info("display: showing this Mac's own (\(HostDisplayManager.describe(others)); asked for \(request.display), "
                + "can make one: \(VirtualDisplay.isAvailable), viewer scale \(request.viewportScale))")
            // One made earlier — for this viewer, or left from the one before — has to go first.
            if display != nil {
                if users.contains(session) { await willSwitch() }
                users.remove(session)
                for _ in 0..<60 where !users.isEmpty { try? await Task.sleep(nanoseconds: 50_000_000) } // an earlier session is still leaving
                if users.isEmpty { await removeAndWait() }
            }
            return nil
        }
        removal?.cancel()
        removal = nil

        if let existing = display {
            if existing.shape != shape {
                guard existing.apply(shape) else {
                    Log.error("display: could not change the viewer's display to \(shape); showing this Mac's own")
                    return nil
                }
                await settle(existing)
                if existing.hasWantedSize {
                    Log.info(String(format: "display: now %@ (%.0f ms)", HostDisplayManager.describe(existing.displayID), (Clock.now() - began) * 1000))
                } else {
                    // Still the viewer's display, and still shown: the stream is scaled to the window as for any other.
                    Log.error("display: asked for \(shape), got \(HostDisplayManager.describe(existing.displayID))")
                }
            }
            users.insert(session)
            return existing.displayID
        }

        Log.info("display: making one for the viewer (\(shape)); this Mac has \(HostDisplayManager.describe(others))")
        await willSwitch()
        guard let fresh = VirtualDisplay(shape: shape) else {
            Log.error("display: could not make a display for the viewer; showing this Mac's own")
            return nil
        }
        setCurrent(fresh)
        await settle(fresh)
        guard fresh.hasWantedSize else {
            Log.error("display: the display made for the viewer did not come up as asked (\(HostDisplayManager.describe(fresh.displayID))); showing this Mac's own")
            await removeAndWait()
            return nil
        }
        // The viewer has to be looking at the desktop, not at an empty extra screen beside it. With no
        // monitor attached the new display is the only one and there is nothing to do. Otherwise whatever
        // else is there shows the same picture for as long as the viewer stays.
        let remaining = otherDisplays
        if !remaining.isEmpty, !leavesOtherDisplaysAlone {
            mirror(remaining, onto: fresh.displayID)
            try? await Task.sleep(nanoseconds: 400_000_000)
            await settle(fresh)
            let main = CGMainDisplayID()
            guard main == fresh.displayID || CGDisplayMirrorsDisplay(main) == fresh.displayID, fresh.hasWantedSize else {
                Log.error("display: the display made for the viewer did not become the desktop (main is \(HostDisplayManager.describe(main))); showing this Mac's own")
                await removeAndWait()
                return nil
            }
        }
        watchForMonitors()
        Log.info(String(format: "display: made %@ in %.0f ms; also present: %@", HostDisplayManager.describe(fresh.displayID), (Clock.now() - began) * 1000,
                        HostDisplayManager.describe(remaining)))
        users.insert(session)
        return fresh.displayID
    }

    /// A session has ended. The display made for its viewer may stay for the viewer's return.
    func release(session: UUID) async {
        users.remove(session)
        guard display != nil, users.isEmpty else { return }
        guard sharing else {
            await removeAndWait()
            return
        }
        // With no monitor attached, keep it: see `lingerSeconds`.
        guard HostDisplayManager.hasOwnMonitor(among: otherDisplays), removal == nil else { return }
        let work = DispatchWorkItem { [weak self] in
            MainActor.assumeIsolated {
                guard let self, self.removal != nil, self.users.isEmpty else { return }
                self.removal = nil
                self.removeNow()
            }
        }
        removal = work
        DispatchQueue.main.asyncAfter(deadline: .now() + HostDisplayManager.lingerSeconds, execute: work)
    }

    /// Sharing was switched on or off. Nothing made for a viewer outlives sharing.
    func setSharing(_ on: Bool) {
        sharing = on
        if !on, users.isEmpty { removeNow() }
    }

    private func removeNow() {
        removal?.cancel()
        removal = nil
        guard display != nil else { return }
        // Give the other displays their own picture back before the one they follow goes away.
        if !mirrored.isEmpty {
            var config: CGDisplayConfigRef?
            if CGBeginDisplayConfiguration(&config) == .success {
                for id in mirrored where CGDisplayIsOnline(id) != 0 { CGConfigureDisplayMirrorOfDisplay(config, id, kCGNullDirectDisplay) }
                CGCompleteDisplayConfiguration(config, .forAppOnly)
            }
            mirrored.removeAll()
        }
        setCurrent(nil) // the last reference: the display goes with it
        Log.info("display: removed the display made for the viewer")
    }

    /// Remove the display and wait until this Mac's own is the desktop again (with no monitor attached,
    /// the system brings its stand-in back a moment after the last display goes).
    private func removeAndWait() async {
        guard let old = display?.displayID else { return }
        removeNow()
        for _ in 0..<100 {
            if CGDisplayIsOnline(old) == 0, CGMainDisplayID() != old, !HostDisplayManager.onlineDisplays().isEmpty { return }
            try? await Task.sleep(nanoseconds: 20_000_000)
        }
    }

    private func mirror(_ others: [CGDirectDisplayID], onto master: CGDirectDisplayID) {
        var config: CGDisplayConfigRef?
        guard CGBeginDisplayConfiguration(&config) == .success else { return }
        for id in others { CGConfigureDisplayMirrorOfDisplay(config, id, master) }
        // For this app only: the arrangement is the user's again the moment the app goes away, however it goes.
        if CGCompleteDisplayConfiguration(config, .forAppOnly) == .success {
            mirrored = others
        } else {
            Log.error("display: could not make the other displays follow the viewer's")
        }
    }

    /// Wait for the window server to bring the display up in the mode asked for (normally a few tens of
    /// milliseconds). If it has had time to and is in another of the modes on offer — the same size at
    /// one pixel per point, or 60 Hz — switch it; and once more, later, if that didn't take.
    private func settle(_ d: VirtualDisplay) async {
        var nudges = 0
        for attempt in 0..<150 {
            if d.isSettled { return }
            if nudges < 2, attempt >= 8 + nudges * 50, d.selectWantedMode() { nudges += 1 }
            try? await Task.sleep(nanoseconds: 15_000_000)
        }
    }

    // MARK: A monitor is plugged in

    /// A display kept between sessions because this Mac had no monitor must not stay once it gets one:
    /// it would be an invisible second screen for windows to get lost on.
    private func watchForMonitors() {
        guard !watching else { return }
        watching = true
        CGDisplayRegisterReconfigurationCallback({ _, flags, _ in
            guard !flags.contains(.beginConfigurationFlag) else { return }
            DispatchQueue.main.async { MainActor.assumeIsolated { HostDisplayManager.shared.displaysChanged() } }
        }, nil)
    }

    private func displaysChanged() {
        guard display != nil, users.isEmpty, removal == nil else { return }
        review?.cancel()
        let work = DispatchWorkItem { [weak self] in
            MainActor.assumeIsolated {
                guard let self, self.display != nil, self.users.isEmpty, self.removal == nil,
                      HostDisplayManager.hasOwnMonitor(among: self.otherDisplays) else { return }
                Log.info("display: this Mac has a monitor now (\(HostDisplayManager.describe(self.otherDisplays)))")
                self.removeNow()
            }
        }
        review = work
        DispatchQueue.main.asyncAfter(deadline: .now() + 1.5, execute: work) // let the arrangement settle first
    }
}
