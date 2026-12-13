// Turns a square artwork PNG into a macOS .iconset: crops to the artwork's
// tile (non-white, non-transparent pixels), fits it to the 824/1024 icon grid,
// clips it to the standard squircle and adds the system-style drop shadow.
// Usage: swift scripts/icon-from-png.swift <art.png> <out.iconset>
import AppKit

let args = CommandLine.arguments
guard args.count == 3, let src = NSImage(contentsOfFile: args[1]), let tiff = src.tiffRepresentation, let rep = NSBitmapImageRep(data: tiff) else {
    print("usage: icon-from-png.swift art.png out.iconset"); exit(1)
}
let w = rep.pixelsWide, h = rep.pixelsHigh
var minX = w, minY = h, maxX = 0, maxY = 0
for y in stride(from: 0, to: h, by: 2) {
    for x in stride(from: 0, to: w, by: 2) {
        guard let c = rep.colorAt(x: x, y: y)?.usingColorSpace(.deviceRGB) else { continue }
        let isBg = c.alphaComponent < 0.5 || (c.redComponent > 0.93 && c.greenComponent > 0.93 && c.blueComponent > 0.93)
        if !isBg { minX = min(minX, x); maxX = max(maxX, x); minY = min(minY, y); maxY = max(maxY, y) }
    }
}
// Trim the soft shadow edge a little so the mask lands on the tile itself.
let inset = 6
let crop = NSRect(x: minX + inset, y: h - maxY + inset, width: maxX - minX - 2 * inset, height: maxY - minY - 2 * inset)
print("tile:", crop)

try? FileManager.default.createDirectory(atPath: args[2], withIntermediateDirectories: true)
func render(_ px: Int) -> Data {
    let out = NSBitmapImageRep(bitmapDataPlanes: nil, pixelsWide: px, pixelsHigh: px, bitsPerSample: 8, samplesPerPixel: 4, hasAlpha: true, isPlanar: false, colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0)!
    NSGraphicsContext.saveGraphicsState()
    NSGraphicsContext.current = NSGraphicsContext(bitmapImageRep: out)
    NSGraphicsContext.current?.imageInterpolation = .high
    let s = CGFloat(px) / 1024
    let body = NSRect(x: 100 * s, y: 100 * s, width: 824 * s, height: 824 * s)
    let shape = NSBezierPath(roundedRect: body, xRadius: 185 * s, yRadius: 185 * s)
    NSGraphicsContext.saveGraphicsState()
    let shadow = NSShadow()
    shadow.shadowColor = NSColor.black.withAlphaComponent(0.3)
    shadow.shadowBlurRadius = 20 * s
    shadow.shadowOffset = NSSize(width: 0, height: -8 * s)
    shadow.set()
    NSColor(white: 0.1, alpha: 1).setFill()
    shape.fill()
    NSGraphicsContext.restoreGraphicsState()
    NSGraphicsContext.saveGraphicsState()
    shape.addClip()
    src.draw(in: body, from: crop, operation: .sourceOver, fraction: 1)
    NSGraphicsContext.restoreGraphicsState()
    NSColor(white: 1, alpha: 0.08).setStroke()
    shape.lineWidth = max(1, 2 * s)
    shape.stroke()
    NSGraphicsContext.restoreGraphicsState()
    return out.representation(using: .png, properties: [:])!
}
for (name, px) in [("16x16", 16), ("16x16@2x", 32), ("32x32", 32), ("32x32@2x", 64), ("128x128", 128), ("128x128@2x", 256), ("256x256", 256), ("256x256@2x", 512), ("512x512", 512), ("512x512@2x", 1024)] {
    try! render(px).write(to: URL(fileURLWithPath: "\(args[2])/icon_\(name).png"))
}
print("wrote", args[2])
