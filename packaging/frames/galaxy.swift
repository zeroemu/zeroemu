// The Galaxy phones' frames, seen from the front, screen left clear, for zeroemu's window
// (src/gpu/frames.rs). Drawn in code from measures, not from Samsung's pictures or its
// emulator skins, which may not be passed on; scripts/make-frames.sh writes them into
// packaging/frames/.
//
// The body's size and the screen's come from Samsung's specifications (body in
// millimetres, screen in pixels, and its diagonal as a full rectangle). The screens' corner
// radii are what Android has for them on the phones themselves. The rest, the body's corner
// radius, the camera's hole and the buttons, is measured on pictures of the phones, but for
// the S25+'s hole, which is the S25's in millimetres.
//
// Run: swift packaging/frames/galaxy.swift <folder>
// It writes <folder>/<id>.png for each, and prints its line of numbers for frames.rs.
import CoreGraphics
import Foundation
import ImageIO

struct Phone {
    let id: String
    /// Millimetres.
    let body: (w: Double, h: Double)
    /// Pixels.
    let screen: (w: Int, h: Int)
    /// The screen's diagonal were its corners square, millimetres.
    let diagonal: Double
    /// Corner radii, millimetres.
    let bodyCorner: Double, screenCorner: Double
    /// The camera's hole: diameter, and its middle from the screen's top, millimetres.
    let hole: (d: Double, y: Double)
    /// On the right side, from the body's top: start and length, millimetres.
    let buttons: [(y: Double, h: Double)]
    /// The metal's colour.
    let metal: UInt32
}

let phones = [
    Phone(id: "galaxy_s25", body: (70.5, 146.9), screen: (1080, 2340), diagonal: 156.4,
          bodyCorner: 8.7, screenCorner: 6.2, hole: (3.4, 3.5), buttons: [(26.4, 20.0), (56.1, 11.0)], metal: 0x3d4e65),
    Phone(id: "galaxy_s25_plus", body: (75.8, 158.4), screen: (1440, 3120), diagonal: 169.1,
          bodyCorner: 9.6, screenCorner: 7.42, hole: (3.4, 3.5), buttons: [(28.1, 20.0), (57.9, 11.0)], metal: 0xadb0b0),
    Phone(id: "galaxy_s25_ultra", body: (77.6, 162.8), screen: (1440, 3120), diagonal: 174.2,
          bodyCorner: 5.4, screenCorner: 2.85, hole: (3.4, 3.5), buttons: [(31.1, 20.8), (61.5, 11.6)], metal: 0x5a595b),
    Phone(id: "galaxy_s26", body: (71.7, 149.6), screen: (1080, 2340), diagonal: 159.3,
          bodyCorner: 7.6, screenCorner: 5.2, hole: (3.7, 3.8), buttons: [(25.7, 19.9), (55.4, 13.3)], metal: 0x686884),
    Phone(id: "galaxy_s26_ultra", body: (78.1, 163.6), screen: (1440, 3120), diagonal: 174.9,
          bodyCorner: 7.6, screenCorner: 5.35, hole: (3.95, 4.0), buttons: [(30.9, 20.0), (60.5, 13.3)], metal: 0x494d53),
]

let space = CGColorSpace(name: CGColorSpace.sRGB)!

func mix(_ hex: UInt32, _ light: Double) -> CGColor {
    // light: -1 black, 0 the colour, 1 white.
    let c = [16, 8, 0].map { Double((hex >> UInt32($0)) & 0xff) / 255 }
    let m = c.map { light < 0 ? $0 * (1 + light) : $0 + (1 - $0) * light }
    return CGColor(srgbRed: m[0], green: m[1], blue: m[2], alpha: 1)
}

/// How light the metal is `t` of the way (0 to 1) from the body's edge to the glass: a
/// rounded edge lit from the front, dark where it turns away at either side.
func sheen(_ t: Double) -> Double {
    let stops: [(Double, Double)] = [(0, -0.78), (0.10, -0.45), (0.30, 0.02), (0.48, 0.26), (0.62, 0.10), (0.85, -0.35), (1, -0.62)]
    for (a, b) in zip(stops, stops.dropFirst()) where t <= b.0 {
        return a.1 + (b.1 - a.1) * (t - a.0) / (b.0 - a.0)
    }
    return stops.last!.1
}

func draw(_ p: Phone, into folder: String) {
    let (sw, sh) = (Double(p.screen.w), Double(p.screen.h))
    /// Pixels of the screen's to a millimetre.
    let k = (sw * sw + sh * sh).squareRoot() / p.diagonal
    // Whole pixels, the same on both sides of the screen, so that its edges are sharp.
    let side = ((p.body.w * k - sw) / 2).rounded(), top = ((p.body.h * k - sh) / 2).rounded()
    let (bw, bh) = (sw + 2 * side, sh + 2 * top)
    let out = (0.45 * k).rounded() // how far the buttons stand out
    let size = (w: Int(bw + out), h: Int(bh))
    let ctx = CGContext(data: nil, width: size.w, height: size.h, bitsPerComponent: 8, bytesPerRow: size.w * 4,
                        space: space, bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue)!
    // From the top left, as the numbers are.
    ctx.translateBy(x: 0, y: CGFloat(size.h))
    ctx.scaleBy(x: 1, y: -1)
    let body = CGRect(x: 0, y: 0, width: bw, height: bh)
    func rounded(_ inset: Double, _ corner: Double) -> CGPath {
        let r = body.insetBy(dx: inset, dy: inset)
        return CGPath(roundedRect: r, cornerWidth: max(corner - inset, 1), cornerHeight: max(corner - inset, 1), transform: nil)
    }

    // The buttons, half under the body.
    for b in p.buttons {
        let r = CGRect(x: bw - out, y: (b.y * k).rounded(), width: 2 * out, height: (b.h * k).rounded())
        ctx.addPath(CGPath(roundedRect: r, cornerWidth: out * 0.45, cornerHeight: out * 0.45, transform: nil))
        ctx.setFillColor(mix(p.metal, -0.72))
        ctx.fillPath()
        let lit = r.insetBy(dx: 1.5, dy: 2.5)
        ctx.addPath(CGPath(roundedRect: lit, cornerWidth: out * 0.35, cornerHeight: out * 0.35, transform: nil))
        ctx.setFillColor(mix(p.metal, -0.22))
        ctx.fillPath()
    }

    // The metal, ring in ring, each a little further in.
    let corner = p.bodyCorner * k
    let rim = (1.05 * k).rounded()
    for i in 0...Int(rim * 2) {
        let d = Double(i) / 2
        ctx.addPath(rounded(d, corner))
        ctx.setFillColor(mix(p.metal, sheen(d / rim)))
        ctx.fillPath()
    }
    // Where it is cut for the antennas: across the metal, near the corners.
    ctx.saveGState()
    ctx.addPath(rounded(0.5, corner))
    ctx.clip()
    ctx.setFillColor(mix(p.metal, -0.68))
    let cut = (0.75 * k).rounded(), from = (p.bodyCorner + 5.5) * k
    for y in [from, bh - from - cut] {
        for x in [0, bw - rim] { ctx.fill(CGRect(x: x, y: y.rounded(), width: rim, height: cut)) }
    }
    for (x, y) in [(bw - from - cut, 0.0), (from, bh - rim)] {
        ctx.fill(CGRect(x: x.rounded(), y: y, width: cut, height: rim))
    }
    ctx.restoreGState()
    // The glass's edge, and the black around the screen.
    ctx.addPath(rounded(rim, corner))
    ctx.setFillColor(mix(0x6d6f73, -0.1))
    ctx.fillPath()
    ctx.addPath(rounded(rim + 1.5, corner))
    ctx.setFillColor(mix(0, 0))
    ctx.fillPath()

    // The screen.
    let opening = CGRect(x: side, y: top, width: sw, height: sh)
    let screenCorner = (p.screenCorner * k).rounded()
    ctx.setBlendMode(.clear)
    ctx.addPath(CGPath(roundedRect: opening, cornerWidth: screenCorner, cornerHeight: screenCorner, transform: nil))
    ctx.fillPath()
    ctx.setBlendMode(.normal)

    // The camera, in its hole.
    let d = (p.hole.d * k / 2).rounded() * 2, middle = CGPoint(x: side + sw / 2, y: top + (p.hole.y * k).rounded())
    func disc(_ r: Double, _ c: CGColor, _ at: CGPoint) {
        ctx.setFillColor(c)
        ctx.fillEllipse(in: CGRect(x: at.x - r, y: at.y - r, width: 2 * r, height: 2 * r))
    }
    disc(d / 2, mix(0, 0), middle)
    disc(d * 0.34, mix(0x0c0d10, 0), middle)
    disc(d * 0.27, mix(0x05060a, 0), middle)
    let lens = CGGradient(colorsSpace: space, colors: [mix(0x2b3a66, 0), mix(0x10152c, 0), mix(0x05060a, 0)] as CFArray, locations: [0, 0.55, 1])!
    ctx.drawRadialGradient(lens, startCenter: middle, startRadius: 0, endCenter: middle, endRadius: d * 0.19, options: [])
    disc(d * 0.035, mix(0x9fb0e0, 0), CGPoint(x: middle.x + d * 0.07, y: middle.y - d * 0.07))

    let url = URL(fileURLWithPath: folder).appendingPathComponent(p.id + ".png")
    let file = CGImageDestinationCreateWithURL(url as CFURL, "public.png" as CFString, 1, nil)!
    CGImageDestinationAddImage(file, ctx.makeImage()!, nil)
    guard CGImageDestinationFinalize(file) else { fatalError("can't write \(url.path)") }
    print("\(p.id): size (\(size.w), \(size.h)), screen (\(Int(side)), \(Int(top)), \(p.screen.w), \(p.screen.h)), corner \(Int(screenCorner)), "
        + "hole (\(sw / 2), \((p.hole.y * k).rounded()), \(d)), body corner \(Int(corner))")
}

guard CommandLine.arguments.count == 2 else { fatalError("usage: swift galaxy.swift <folder>") }
for p in phones { draw(p, into: CommandLine.arguments[1]) }
