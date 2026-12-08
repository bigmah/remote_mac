import Foundation

/// The size, sharpness and refresh rate of a display made to fit a viewer (see `RemoteDisplayChoice`).
public struct MatchedDisplayShape: Equatable, Sendable {
    public var pointsWide: Int
    public var pointsHigh: Int
    /// Two pixels per point (Retina) rather than one.
    public var hiDPI: Bool
    public var refreshRate: Int

    public var pixelsWide: Int { pointsWide * (hiDPI ? 2 : 1) }
    public var pixelsHigh: Int { pointsHigh * (hiDPI ? 2 : 1) }

    public init(pointsWide: Int, pointsHigh: Int, hiDPI: Bool, refreshRate: Int) {
        self.pointsWide = pointsWide
        self.pointsHigh = pointsHigh
        self.hiDPI = hiDPI
        self.refreshRate = refreshRate
    }

    /// The display that fits a viewer: its window's size in points, its screen's sharpness and refresh
    /// rate. Nil if the viewer didn't say how many pixels make a point on its screen (an older viewer).
    ///
    /// - Parameters:
    ///   - maxPixelsWide, maxPixelsHigh: the most pixels the display can hold.
    ///   - minPointsWide, minPointsHigh: a small window still gets a desktop big enough to work on, in the
    ///     window's shape; the stream is scaled down to fit, as it is for any display larger than the window.
    public init?(fitting request: VideoRequest, maxPixelsWide: Int = 7680, maxPixelsHigh: Int = 4320, minPointsWide: Int = 1024, minPointsHigh: Int = 640) {
        let scale = min(Int(request.viewportScale), 2)
        guard scale >= 1, request.viewportWidth >= 64, request.viewportHeight >= 64 else { return nil }
        var wide = Double(request.viewportWidth) / Double(scale), high = Double(request.viewportHeight) / Double(scale)
        let grow = max(1, Double(minPointsWide) / wide, Double(minPointsHigh) / high)
        let shrink = min(1, Double(maxPixelsWide) / (wide * grow * Double(scale)), Double(maxPixelsHigh) / (high * grow * Double(scale)))
        wide *= grow * shrink
        high *= grow * shrink
        // Whole points — and at one pixel per point an even number of them, because the stream's sides are
        // even: a display one pixel wider than its stream would be resampled, softening every glyph.
        let step = scale == 1 ? 2.0 : 1.0
        let w = Int(((wide + 0.001) / step).rounded(.down) * step), h = Int(((high + 0.001) / step).rounded(.down) * step)
        guard w >= 320, h >= 200 else { return nil }
        self.init(pointsWide: w, pointsHigh: h, hiDPI: scale == 2, refreshRate: request.maxFPS > 60 ? Int(min(request.maxFPS, 120)) : 60)
    }
}
