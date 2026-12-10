import SwiftUI

/// The four stages of a recording as pictograms for a stamped front plate:
/// thick, plain, and cut with stencil bridges (the plate that holds an island
/// in place) instead of fine inner lines.
enum Piktogramm: Sendable {
    case mikro, handy, wolke, monitor
}

/// A pictogram drawn on a 24 x 24 grid, scaled into the shortest side of the
/// rect. `kraeftig` makes the strokes and rings a little heavier (Increase Contrast).
struct PiktogrammForm: Shape {
    let art: Piktogramm
    var kraeftig = false

    func path(in rect: CGRect) -> Path {
        let s = min(rect.width, rect.height) / 24
        let roh = Self.raster(art, extra: kraeftig ? 0.55 : 0)
        return roh.applying(CGAffineTransform(a: s, b: 0, c: 0, d: s,
                                              tx: rect.midX - 12 * s, ty: rect.midY - 12 * s))
    }

    /// Bridges are the gaps in a ring (1.6 units), slits the gaps across a body.
    private static func raster(_ art: Piktogramm, extra e: CGFloat) -> Path {
        switch art {
        case .mikro:
            // capsule with two grille slits, cradle open at the top, stem and foot
            let kapsel = Path(roundedRect: CGRect(x: 8 - e / 2, y: 1.5, width: 8 + e, height: 13), cornerRadius: 4 + e / 2)
                .subtracting(Path(CGRect(x: 0, y: 5.6, width: 24, height: 1.3)))
                .subtracting(Path(CGRect(x: 0, y: 9.2, width: 24, height: 1.3)))
            var buegel = Path()
            buegel.move(to: CGPoint(x: 4, y: 9.5))
            buegel.addLine(to: CGPoint(x: 4, y: 11))
            buegel.addCurve(to: CGPoint(x: 12, y: 19), control1: CGPoint(x: 4, y: 15.418), control2: CGPoint(x: 7.582, y: 19))
            buegel.addCurve(to: CGPoint(x: 20, y: 11), control1: CGPoint(x: 16.418, y: 19), control2: CGPoint(x: 20, y: 15.418))
            buegel.addLine(to: CGPoint(x: 20, y: 9.5))
            let rahmen = buegel.strokedPath(StrokeStyle(lineWidth: 2.3 + e, lineCap: .round, lineJoin: .round))
            let fuss = Path(CGRect(x: 10.85 - e / 2, y: 18.5, width: 2.3 + e, height: 3.5))
                .union(Path(roundedRect: CGRect(x: 7.5, y: 21.3, width: 9, height: 1.9), cornerRadius: 0.9))
            return kapsel.union(rahmen).union(fuss)
        case .handy:
            // a plain body: the screen is a dark pane in a bezel, a speaker slit above
            // and a home dot below it are cut out of the bezel; no bridge
            let aussen = Path(roundedRect: CGRect(x: 5.2, y: 1, width: 13.6, height: 22), cornerRadius: 3.4)
            let schirm = Path(roundedRect: CGRect(x: 8 + e, y: 4.6 + e, width: 8 - 2 * e, height: 12.6 - 2 * e), cornerRadius: 1)
            let schlitz = Path(roundedRect: CGRect(x: 10.2, y: 2.35, width: 3.6, height: 1.1), cornerRadius: 0.55)
            let punkt = Path(ellipseIn: CGRect(x: 10.8, y: 18.7, width: 2.4, height: 2.4))
            return aussen.subtracting(schirm).subtracting(schlitz).subtracting(punkt)
        case .wolke:
            return Path(ellipseIn: CGRect(x: 2, y: 11, width: 9, height: 9))
                .union(Path(ellipseIn: CGRect(x: 5.8, y: 4.3, width: 12.4, height: 12.4)))
                .union(Path(ellipseIn: CGRect(x: 13, y: 11, width: 9, height: 9)))
                .union(Path(CGRect(x: 6.5, y: 14, width: 11, height: 6)))
        case .monitor:
            // screen ring with a bridge at the foot, neck and stand below it
            let aussen = Path(roundedRect: CGRect(x: 2, y: 3, width: 20, height: 14), cornerRadius: 2.2)
            let innen = Path(roundedRect: CGRect(x: 5.4 + e, y: 6.2 + e, width: 13.2 - 2 * e, height: 7.6 - 2 * e), cornerRadius: 0.8)
            let ring = aussen.subtracting(innen).subtracting(Path(CGRect(x: 11.2, y: 13, width: 1.6, height: 6)))
            let fuss = Path(CGRect(x: 10.6, y: 18.4, width: 2.8, height: 2.2))
                .union(Path(roundedRect: CGRect(x: 6.5, y: 20.4, width: 11, height: 1.9), cornerRadius: 0.9))
            return ring.union(fuss)
        }
    }
}
