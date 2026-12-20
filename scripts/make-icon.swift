// Draws the app icon and writes every size the asset catalog wants: the macOS sizes on their
// plate, and one full-bleed 1024 for iOS (which rounds the corners itself).
// Usage: swift scripts/make-icon.swift apple/Nix3Code/Assets.xcassets/AppIcon.appiconset
import AppKit

let out = URL(fileURLWithPath: CommandLine.arguments[1])

func draw(_ px: Int, fullBleed: Bool = false) -> Data {
    let rep = NSBitmapImageRep(
        bitmapDataPlanes: nil, pixelsWide: px, pixelsHigh: px, bitsPerSample: 8,
        samplesPerPixel: 4, hasAlpha: true, isPlanar: false, colorSpaceName: .deviceRGB,
        bytesPerRow: 0, bitsPerPixel: 0)!
    NSGraphicsContext.current = NSGraphicsContext(bitmapImageRep: rep)
    let c = NSGraphicsContext.current!.cgContext
    // Work in a 1024 grid; the plate is the standard 824 squircle.
    c.scaleBy(x: CGFloat(px) / 1024, y: CGFloat(px) / 1024)
    let plate = CGRect(x: 100, y: 100, width: 824, height: 824)
    if fullBleed {
        // The plate fills the canvas, square-cornered.
        c.translateBy(x: 512, y: 512)
        c.scaleBy(x: 1024.0 / 824, y: 1024.0 / 824)
        c.translateBy(x: -512, y: -512)
    }
    let radius: CGFloat = fullBleed ? 0 : 186
    let shape = CGPath(roundedRect: plate, cornerWidth: radius, cornerHeight: radius, transform: nil)

    c.saveGState()
    if !fullBleed {
        c.setShadow(offset: CGSize(width: 0, height: -10), blur: 24,
                    color: CGColor(gray: 0, alpha: 0.35))
    }
    c.addPath(shape)
    c.setFillColor(CGColor(red: 0.10, green: 0.12, blue: 0.22, alpha: 1))
    c.fillPath()
    c.restoreGState()

    c.saveGState()
    c.addPath(shape)
    c.clip()
    let colors = [
        CGColor(red: 0.16, green: 0.20, blue: 0.38, alpha: 1),
        CGColor(red: 0.06, green: 0.07, blue: 0.14, alpha: 1),
    ] as CFArray
    let gradient = CGGradient(colorsSpace: CGColorSpaceCreateDeviceRGB(), colors: colors,
                              locations: [0, 1])!
    c.drawLinearGradient(gradient, start: CGPoint(x: 512, y: 924), end: CGPoint(x: 512, y: 100),
                         options: [])
    c.restoreGState()

    // A hexagon, for Nix.
    let center = CGPoint(x: 512, y: 512)
    let hex = CGMutablePath()
    for i in 0..<6 {
        let a = CGFloat(i) * .pi / 3 + .pi / 6
        let p = CGPoint(x: center.x + 300 * cos(a), y: center.y + 300 * sin(a))
        if i == 0 { hex.move(to: p) } else { hex.addLine(to: p) }
    }
    hex.closeSubpath()
    c.addPath(hex)
    c.setStrokeColor(CGColor(red: 0.49, green: 0.73, blue: 0.96, alpha: 1))
    c.setLineWidth(40)
    c.setLineJoin(.round)
    c.strokePath()

    // A prompt inside it: chevron and cursor.
    c.setStrokeColor(CGColor(gray: 1, alpha: 1))
    c.setLineWidth(52)
    c.setLineCap(.round)
    c.setLineJoin(.round)
    c.move(to: CGPoint(x: 392, y: 612))
    c.addLine(to: CGPoint(x: 502, y: 512))
    c.addLine(to: CGPoint(x: 392, y: 412))
    c.strokePath()
    c.move(to: CGPoint(x: 548, y: 412))
    c.addLine(to: CGPoint(x: 648, y: 412))
    c.strokePath()

    NSGraphicsContext.current = nil
    return rep.representation(using: .png, properties: [:])!
}

var images: [[String: String]] = []
for (size, scale) in [(16, 1), (16, 2), (32, 1), (32, 2), (128, 1), (128, 2), (256, 1), (256, 2),
                      (512, 1), (512, 2)] {
    let name = "icon_\(size)x\(size)\(scale == 2 ? "@2x" : "").png"
    try draw(size * scale).write(to: out.appendingPathComponent(name))
    images.append(["idiom": "mac", "size": "\(size)x\(size)", "scale": "\(scale)x",
                   "filename": name])
}
try draw(1024, fullBleed: true).write(to: out.appendingPathComponent("icon_ios_1024.png"))
images.append(["idiom": "universal", "platform": "ios", "size": "1024x1024", "filename": "icon_ios_1024.png"])
let contents: [String: Any] = ["images": images, "info": ["author": "xcode", "version": 1]]
try JSONSerialization.data(withJSONObject: contents, options: [.prettyPrinted, .sortedKeys])
    .write(to: out.appendingPathComponent("Contents.json"))
