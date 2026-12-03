// Draws the app icon and writes App/Resources/AppIcon.icns.   usage: swift scripts/make-icon.swift
import AppKit
import CoreGraphics
import Foundation

func draw(size: Int) -> Data {
    let s = CGFloat(size)
    let ctx = CGContext(data: nil, width: size, height: size, bitsPerComponent: 8, bytesPerRow: 0, space: CGColorSpace(name: CGColorSpace.sRGB)!,
                        bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue)!
    ctx.scaleBy(x: s / 1024, y: s / 1024)

    // Standard macOS icon plate: 824 pt rounded square centred on a 1024 canvas.
    let plate = CGRect(x: 100, y: 100, width: 824, height: 824)
    let platePath = CGPath(roundedRect: plate, cornerWidth: 185, cornerHeight: 185, transform: nil)
    ctx.saveGState()
    ctx.setShadow(offset: CGSize(width: 0, height: -10), blur: 24, color: CGColor(gray: 0, alpha: 0.35))
    ctx.addPath(platePath)
    ctx.setFillColor(CGColor(red: 0.10, green: 0.12, blue: 0.30, alpha: 1))
    ctx.fillPath()
    ctx.restoreGState()
    ctx.saveGState()
    ctx.addPath(platePath)
    ctx.clip()
    let colors = [CGColor(red: 0.20, green: 0.46, blue: 0.98, alpha: 1), CGColor(red: 0.33, green: 0.20, blue: 0.80, alpha: 1)] as CFArray
    let gradient = CGGradient(colorsSpace: CGColorSpace(name: CGColorSpace.sRGB)!, colors: colors, locations: [0, 1])!
    ctx.drawLinearGradient(gradient, start: CGPoint(x: 200, y: 924), end: CGPoint(x: 824, y: 100), options: [])
    ctx.restoreGState()

    // A display…
    let screen = CGRect(x: 232, y: 372, width: 560, height: 372)
    ctx.addPath(CGPath(roundedRect: screen, cornerWidth: 40, cornerHeight: 40, transform: nil))
    ctx.setFillColor(CGColor(gray: 1, alpha: 0.96))
    ctx.fillPath()
    // …showing another, smaller display (the remote Mac)…
    let inner = CGRect(x: 322, y: 440, width: 380, height: 236)
    ctx.addPath(CGPath(roundedRect: inner, cornerWidth: 22, cornerHeight: 22, transform: nil))
    ctx.setFillColor(CGColor(red: 0.22, green: 0.36, blue: 0.92, alpha: 1))
    ctx.fillPath()
    // …a camera lens above it…
    ctx.setFillColor(CGColor(gray: 1, alpha: 0.96))
    ctx.fillEllipse(in: CGRect(x: 476, y: 772, width: 72, height: 72))
    ctx.setFillColor(CGColor(red: 0.25, green: 0.30, blue: 0.86, alpha: 1))
    ctx.fillEllipse(in: CGRect(x: 497, y: 793, width: 30, height: 30))
    // …and a stand.
    ctx.setFillColor(CGColor(gray: 1, alpha: 0.96))
    ctx.fill(CGRect(x: 482, y: 300, width: 60, height: 76))
    ctx.addPath(CGPath(roundedRect: CGRect(x: 392, y: 262, width: 240, height: 44), cornerWidth: 22, cornerHeight: 22, transform: nil))
    ctx.fillPath()
    // Pointer on the remote screen: it is being controlled.
    let arrow = CGMutablePath()
    arrow.move(to: CGPoint(x: 470, y: 632))
    arrow.addLine(to: CGPoint(x: 470, y: 498))
    arrow.addLine(to: CGPoint(x: 506, y: 532))
    arrow.addLine(to: CGPoint(x: 532, y: 476))
    arrow.addLine(to: CGPoint(x: 556, y: 487))
    arrow.addLine(to: CGPoint(x: 530, y: 542))
    arrow.addLine(to: CGPoint(x: 580, y: 542))
    arrow.closeSubpath()
    ctx.addPath(arrow)
    ctx.setFillColor(CGColor(gray: 1, alpha: 1))
    ctx.fillPath()

    let rep = NSBitmapImageRep(cgImage: ctx.makeImage()!)
    return rep.representation(using: .png, properties: [:])!
}

let root = URL(fileURLWithPath: CommandLine.arguments[0]).deletingLastPathComponent().deletingLastPathComponent()
let iconset = FileManager.default.temporaryDirectory.appendingPathComponent("RemoteMac-\(UUID().uuidString).iconset")
try! FileManager.default.createDirectory(at: iconset, withIntermediateDirectories: true)
for (points, scale) in [(16, 1), (16, 2), (32, 1), (32, 2), (128, 1), (128, 2), (256, 1), (256, 2), (512, 1), (512, 2)] {
    let name = "icon_\(points)x\(points)\(scale == 2 ? "@2x" : "").png"
    try! draw(size: points * scale).write(to: iconset.appendingPathComponent(name))
}
let out = root.appendingPathComponent("App/Resources/AppIcon.icns")
let p = Process()
p.executableURL = URL(fileURLWithPath: "/usr/bin/iconutil")
p.arguments = ["-c", "icns", iconset.path, "-o", out.path]
try! p.run()
p.waitUntilExit()
try? FileManager.default.removeItem(at: iconset)
print(p.terminationStatus == 0 ? "wrote \(out.path)" : "iconutil failed")
