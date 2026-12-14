// Draws the background of the Rigs installer window (the .dmg).
// Usage: swift scripts/make-dmg-background.swift assets/dmg
// Writes background.png (1x) and background@2x.png into that folder.
//
// The layout matches scripts/dmg-settings.py: a 560 × 420 pt window with the
// Rigs icon at (150, 172) and the Applications link at (410, 172), both icon
// centres in Finder's top-left coordinates. The card under them explains how
// to get past Gatekeeper's "Apple could not verify" alert, since Rigs is signed
// with its own certificate rather than notarized.

import AppKit

let size = NSSize(width: 560, height: 420)
let out = CommandLine.arguments.dropFirst().first ?? "assets/dmg"

func font(_ size: CGFloat, _ weight: NSFont.Weight) -> NSFont { NSFont.systemFont(ofSize: size, weight: weight) }
let ink = NSColor(srgbRed: 0.13, green: 0.13, blue: 0.14, alpha: 1)
let muted = NSColor(srgbRed: 0.42, green: 0.42, blue: 0.44, alpha: 1)

func centered(_ parts: [(String, NSFont, NSColor)], y: CGFloat) {
    let s = NSMutableAttributedString()
    for (text, f, c) in parts { s.append(NSAttributedString(string: text, attributes: [.font: f, .foregroundColor: c])) }
    let w = s.size().width
    s.draw(at: NSPoint(x: (size.width - w) / 2, y: y))
}

func render(scale: CGFloat) -> Data {
    let rep = NSBitmapImageRep(bitmapDataPlanes: nil, pixelsWide: Int(size.width * scale), pixelsHigh: Int(size.height * scale),
                               bitsPerSample: 8, samplesPerPixel: 4, hasAlpha: true, isPlanar: false,
                               colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0)!
    rep.size = size
    let ctx = NSGraphicsContext(bitmapImageRep: rep)!
    NSGraphicsContext.saveGraphicsState()
    // Flip so y grows downwards, like Finder's icon positions.
    NSGraphicsContext.current = NSGraphicsContext(cgContext: ctx.cgContext, flipped: true)
    ctx.cgContext.translateBy(x: 0, y: size.height)
    ctx.cgContext.scaleBy(x: 1, y: -1)

    NSColor(srgbRed: 0.969, green: 0.969, blue: 0.961, alpha: 1).setFill()
    NSRect(origin: .zero, size: size).fill()

    centered([("Drag Rigs to Applications", font(25, .bold), ink)], y: 24)
    centered([("Then open it from your Applications folder.", font(13.5, .regular), muted)], y: 60)

    // Arrow between the two icons.
    let arrow = NSBezierPath()
    arrow.lineWidth = 3
    arrow.lineCapStyle = .round
    arrow.lineJoinStyle = .round
    arrow.move(to: NSPoint(x: 232, y: 172))
    arrow.line(to: NSPoint(x: 326, y: 172))
    arrow.move(to: NSPoint(x: 314, y: 160))
    arrow.line(to: NSPoint(x: 328, y: 172))
    arrow.line(to: NSPoint(x: 314, y: 184))
    NSColor(srgbRed: 0.55, green: 0.55, blue: 0.58, alpha: 1).setStroke()
    arrow.stroke()

    // The Gatekeeper card. Finder's optional tab and path bars can cover about
    // 60 pt at the bottom, so it stays above that.
    let card = NSRect(x: 44, y: 246, width: size.width - 88, height: 82)
    let path = NSBezierPath(roundedRect: card, xRadius: 12, yRadius: 12)
    NSColor.white.setFill()
    path.fill()
    NSColor(srgbRed: 0.88, green: 0.88, blue: 0.87, alpha: 1).setStroke()
    path.lineWidth = 1
    path.stroke()
    centered([("Mac says Apple could not verify Rigs?", font(13.5, .semibold), ink)], y: 260)
    centered([("Click Done, then open ", font(12.5, .regular), muted), ("System Settings › Privacy & Security", font(12.5, .semibold), ink), (".", font(12.5, .regular), muted)], y: 282)
    centered([("Scroll down to Security and click ", font(12.5, .regular), muted), ("Open Anyway", font(12.5, .semibold), ink), (". Only the first time.", font(12.5, .regular), muted)], y: 301)

    NSGraphicsContext.restoreGraphicsState()
    return rep.representation(using: .png, properties: [:])!
}

try FileManager.default.createDirectory(atPath: out, withIntermediateDirectories: true)
try render(scale: 1).write(to: URL(fileURLWithPath: "\(out)/background.png"))
try render(scale: 2).write(to: URL(fileURLWithPath: "\(out)/background@2x.png"))
print("Wrote \(out)/background.png and background@2x.png")
