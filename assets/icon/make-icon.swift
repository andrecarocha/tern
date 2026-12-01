// Generates Tern's app icon: a white tern gliding across a soft sky.
//
//   swift assets/icon/make-icon.swift
//
// Writes Tern.png (1024px preview) and Tern.icns next to this script. Each
// iconset size is drawn from the vector paths rather than downscaled, so
// the small sizes stay crisp.

import CoreGraphics
import Foundation
import ImageIO
import UniformTypeIdentifiers

let outputDir = URL(fileURLWithPath: CommandLine.arguments[0]).deletingLastPathComponent()

func rgb(_ hex: UInt32, _ alpha: CGFloat = 1) -> CGColor {
    CGColor(
        red: CGFloat((hex >> 16) & 0xff) / 255,
        green: CGFloat((hex >> 8) & 0xff) / 255,
        blue: CGFloat(hex & 0xff) / 255,
        alpha: alpha)
}

// Top-down silhouette in a 1024-unit space, head pointing up (+y), centered
// on the origin. Only the right half is listed; the left mirrors it.
func ternPath() -> CGPath {
    let half: [(CGPoint, CGPoint, CGPoint)] = [
        // Head to shoulder.
        (CGPoint(x: 26, y: 250), CGPoint(x: 46, y: 190), CGPoint(x: 46, y: 120)),
        // Leading edge out to the swept wingtip.
        (CGPoint(x: 150, y: 140), CGPoint(x: 320, y: 90), CGPoint(x: 440, y: -50)),
        // Trailing edge back to the body.
        (CGPoint(x: 310, y: 0), CGPoint(x: 160, y: -10), CGPoint(x: 46, y: -50)),
        // Flank to the root of the tail.
        (CGPoint(x: 44, y: -86), CGPoint(x: 34, y: -112), CGPoint(x: 28, y: -130)),
        // Outer tail streamer.
        (CGPoint(x: 52, y: -190), CGPoint(x: 84, y: -240), CGPoint(x: 116, y: -290)),
        // Inner edge of the fork, back to the notch on the center line.
        (CGPoint(x: 70, y: -250), CGPoint(x: 28, y: -205), CGPoint(x: 0, y: -192)),
    ]
    let path = CGMutablePath()
    path.move(to: CGPoint(x: 0, y: 272))
    for (c1, c2, end) in half {
        path.addCurve(to: end, control1: c1, control2: c2)
    }
    // Walk the mirrored half in reverse to close the outline.
    var points: [CGPoint] = [CGPoint(x: 0, y: 272)]
    for (c1, c2, end) in half { points += [c1, c2, end] }
    let mirrored = points.map { CGPoint(x: -$0.x, y: $0.y) }
    var i = mirrored.count - 1
    while i >= 3 {
        path.addCurve(to: mirrored[i - 3], control1: mirrored[i - 1], control2: mirrored[i - 2])
        i -= 3
    }
    path.closeSubpath()
    return path
}

func drawIcon(_ ctx: CGContext, size: CGFloat) {
    ctx.scaleBy(x: size / 1024, y: size / 1024)

    // macOS icon grid: an 824pt rounded square inset 100pt from the canvas.
    let tile = CGRect(x: 100, y: 100, width: 824, height: 824)
    let shape = CGPath(roundedRect: tile, cornerWidth: 185, cornerHeight: 185, transform: nil)

    ctx.saveGState()
    ctx.setShadow(offset: CGSize(width: 0, height: -10), blur: 24, color: rgb(0x0b2a4a, 0.35))
    ctx.addPath(shape)
    ctx.setFillColor(rgb(0x5aa9e6))
    ctx.fillPath()
    ctx.restoreGState()

    ctx.saveGState()
    ctx.addPath(shape)
    ctx.clip()
    let sky = CGGradient(
        colorsSpace: CGColorSpace(name: CGColorSpace.sRGB),
        colors: [rgb(0xbfe6fb), rgb(0x7cc0ef), rgb(0x3f88d4)] as CFArray,
        locations: [0, 0.5, 1])!
    ctx.drawLinearGradient(
        sky, start: CGPoint(x: 512, y: 924), end: CGPoint(x: 512, y: 100), options: [])

    ctx.translateBy(x: 500, y: 500)
    ctx.rotate(by: -0.42)
    ctx.scaleBy(x: 0.74, y: 0.74)
    ctx.translateBy(x: 0, y: 20)
    ctx.setShadow(offset: CGSize(width: 0, height: -14), blur: 30, color: rgb(0x0b3a66, 0.28))
    ctx.addPath(ternPath())
    ctx.setFillColor(rgb(0xffffff))
    ctx.fillPath()
    ctx.restoreGState()
}

func writePNG(pixels: Int, to url: URL) {
    let ctx = CGContext(
        data: nil, width: pixels, height: pixels, bitsPerComponent: 8, bytesPerRow: 0,
        space: CGColorSpace(name: CGColorSpace.sRGB)!,
        bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue)!
    ctx.interpolationQuality = .high
    drawIcon(ctx, size: CGFloat(pixels))
    let dest = CGImageDestinationCreateWithURL(url as CFURL, UTType.png.identifier as CFString, 1, nil)!
    CGImageDestinationAddImage(dest, ctx.makeImage()!, nil)
    guard CGImageDestinationFinalize(dest) else { fatalError("could not write \(url.path)") }
}

let iconset = FileManager.default.temporaryDirectory
    .appendingPathComponent("Tern-\(ProcessInfo.processInfo.processIdentifier).iconset")
try? FileManager.default.removeItem(at: iconset)
try FileManager.default.createDirectory(at: iconset, withIntermediateDirectories: true)
defer { try? FileManager.default.removeItem(at: iconset) }

for points in [16, 32, 128, 256, 512] {
    writePNG(pixels: points, to: iconset.appendingPathComponent("icon_\(points)x\(points).png"))
    writePNG(
        pixels: points * 2, to: iconset.appendingPathComponent("icon_\(points)x\(points)@2x.png"))
}
writePNG(pixels: 1024, to: outputDir.appendingPathComponent("Tern.png"))

let iconutil = Process()
iconutil.executableURL = URL(fileURLWithPath: "/usr/bin/iconutil")
iconutil.arguments = [
    "-c", "icns", iconset.path, "-o", outputDir.appendingPathComponent("Tern.icns").path,
]
try iconutil.run()
iconutil.waitUntilExit()
guard iconutil.terminationStatus == 0 else { fatalError("iconutil failed") }
print("wrote \(outputDir.path)/Tern.png and Tern.icns")
