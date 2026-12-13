// Draws Rigs' app icon at every size macOS wants, into an .iconset folder.
// The mark: three stacked server bars on a near-black squircle, fading top to
// bottom, with one green status light. Flat, vector, no texture.
// Usage: swift scripts/make-icon.swift <out.iconset> [preview.png]
import AppKit

let args = CommandLine.arguments
let out = args.count > 1 ? args[1] : "Rigs.iconset"
try? FileManager.default.createDirectory(atPath: out, withIntermediateDirectories: true)

func hex(_ v: UInt32, _ a: CGFloat = 1) -> NSColor {
    NSColor(srgbRed: CGFloat((v >> 16) & 0xff) / 255, green: CGFloat((v >> 8) & 0xff) / 255, blue: CGFloat(v & 0xff) / 255, alpha: a)
}

/// A continuous-corner rounded rect (the "squircle" macOS icons use),
/// approximated with cubic curves that start the bend earlier than a circle.
func squircle(_ r: NSRect, _ radius: CGFloat) -> NSBezierPath {
    let p = NSBezierPath()
    let k: CGFloat = 1.28 // how far before the corner the curve begins
    let c = min(radius * k, min(r.width, r.height) / 2)
    let (x0, y0, x1, y1) = (r.minX, r.minY, r.maxX, r.maxY)
    p.move(to: NSPoint(x: x0 + c, y: y0))
    p.line(to: NSPoint(x: x1 - c, y: y0))
    p.curve(to: NSPoint(x: x1, y: y0 + c), controlPoint1: NSPoint(x: x1 - c * 0.28, y: y0), controlPoint2: NSPoint(x: x1, y: y0 + c * 0.28))
    p.line(to: NSPoint(x: x1, y: y1 - c))
    p.curve(to: NSPoint(x: x1 - c, y: y1), controlPoint1: NSPoint(x: x1, y: y1 - c * 0.28), controlPoint2: NSPoint(x: x1 - c * 0.28, y: y1))
    p.line(to: NSPoint(x: x0 + c, y: y1))
    p.curve(to: NSPoint(x: x0, y: y1 - c), controlPoint1: NSPoint(x: x0 + c * 0.28, y: y1), controlPoint2: NSPoint(x: x0, y: y1 - c * 0.28))
    p.line(to: NSPoint(x: x0, y: y0 + c))
    p.curve(to: NSPoint(x: x0 + c, y: y0), controlPoint1: NSPoint(x: x0, y: y0 + c * 0.28), controlPoint2: NSPoint(x: x0 + c * 0.28, y: y0))
    p.close()
    return p
}

func draw(_ px: Int) -> NSBitmapImageRep {
    let rep = NSBitmapImageRep(bitmapDataPlanes: nil, pixelsWide: px, pixelsHigh: px, bitsPerSample: 8, samplesPerPixel: 4, hasAlpha: true, isPlanar: false, colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0)!
    NSGraphicsContext.saveGraphicsState()
    NSGraphicsContext.current = NSGraphicsContext(bitmapImageRep: rep)
    NSGraphicsContext.current?.imageInterpolation = .high
    let s = CGFloat(px) / 1024

    // macOS icon grid: an 824pt body centred in 1024, with a soft drop shadow.
    let body = NSRect(x: 100 * s, y: 100 * s, width: 824 * s, height: 824 * s)
    let shape = squircle(body, 145 * s)
    NSGraphicsContext.saveGraphicsState()
    let shadow = NSShadow()
    shadow.shadowColor = NSColor.black.withAlphaComponent(0.30)
    shadow.shadowBlurRadius = 20 * s
    shadow.shadowOffset = NSSize(width: 0, height: -8 * s)
    shadow.set()
    hex(0x141519).setFill()
    shape.fill()
    NSGraphicsContext.restoreGraphicsState()

    // Body: a quiet top-to-bottom graphite gradient and a hairline rim.
    NSGradient(starting: hex(0x2a2c33), ending: hex(0x111215))!.draw(in: shape, angle: -90)
    NSGraphicsContext.saveGraphicsState()
    shape.addClip()
    let sheen = NSBezierPath(ovalIn: NSRect(x: -120 * s, y: 560 * s, width: 1264 * s, height: 760 * s))
    NSGradient(starting: hex(0xffffff, 0.06), ending: hex(0xffffff, 0))!.draw(in: sheen, angle: -90)
    NSGraphicsContext.restoreGraphicsState()
    hex(0xffffff, 0.09).setStroke()
    shape.lineWidth = max(1, 2.5 * s)
    shape.stroke()

    // The mark: three bars, 460 × 96, 40 apart, centred.
    let w: CGFloat = 460, h: CGFloat = 96, gap: CGFloat = 40
    let total = 3 * h + 2 * gap
    let x = (1024 - w) / 2
    let top = (1024 + total) / 2 - h
    let alphas: [CGFloat] = [1.0, 0.62, 0.34]
    for i in 0..<3 {
        let y = top - CGFloat(i) * (h + gap)
        let bar = NSRect(x: x * s, y: y * s, width: w * s, height: h * s)
        let p = NSBezierPath(roundedRect: bar, xRadius: 26 * s, yRadius: 26 * s)
        NSGradient(starting: hex(0xffffff, alphas[i]), ending: hex(0xe6e8ee, alphas[i] * 0.92))!.draw(in: p, angle: -90)
        // A slot on the left of each bar, cut in the body colour.
        let slot = NSRect(x: (x + 44) * s, y: (y + h / 2 - 9) * s, width: 120 * s, height: 18 * s)
        hex(0x1b1c21, 0.55 * alphas[i] + 0.25).setFill()
        NSBezierPath(roundedRect: slot, xRadius: 9 * s, yRadius: 9 * s).fill()
    }
    // One status light on the top bar.
    let c = NSPoint(x: (x + w - 70) * s, y: (top + h / 2) * s)
    let r: CGFloat = 19 * s
    hex(0x22c55e).setFill()
    NSBezierPath(ovalIn: NSRect(x: c.x - r, y: c.y - r, width: r * 2, height: r * 2)).fill()

    NSGraphicsContext.restoreGraphicsState()
    return rep
}

for (name, px) in [("16x16", 16), ("16x16@2x", 32), ("32x32", 32), ("32x32@2x", 64), ("128x128", 128), ("128x128@2x", 256), ("256x256", 256), ("256x256@2x", 512), ("512x512", 512), ("512x512@2x", 1024)] {
    let data = draw(px).representation(using: .png, properties: [:])!
    try! data.write(to: URL(fileURLWithPath: "\(out)/icon_\(name).png"))
}
if args.count > 2 {
    try! draw(1024).representation(using: .png, properties: [:])!.write(to: URL(fileURLWithPath: args[2]))
}
print("wrote \(out)")
