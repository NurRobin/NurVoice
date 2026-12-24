import SwiftUI

/// The outlines of the own devices, the cloud and the swarm, drawn like the
/// desktop's line symbols on a 24 x 24 grid. They scale with the text.
public struct Geraetesymbol: View {
    public enum Art: Sendable {
        case pc, laptop, iphone, ipad, server, cloud
        /// A device of a kind this version does not know.
        case geraet
        /// Several devices that belong together.
        case schwarm
    }

    let art: Art
    @ScaledMetric private var groesse: CGFloat

    /// `groesse`: the side of the square at the default text size.
    public init(_ art: Art, groesse: CGFloat = 22) {
        self.art = art
        _groesse = ScaledMetric(wrappedValue: groesse, relativeTo: .body)
    }

    public var body: some View {
        Umriss(art: art)
            .stroke(style: StrokeStyle(lineWidth: max(1, groesse / 24 * 1.5), lineCap: .round, lineJoin: .round))
            .frame(width: groesse, height: groesse)
            .accessibilityHidden(true)
    }
}

private struct Umriss: Shape {
    let art: Geraetesymbol.Art

    func path(in rect: CGRect) -> Path {
        let s = min(rect.width, rect.height) / 24
        return raster.applying(CGAffineTransform(a: s, b: 0, c: 0, d: s, tx: rect.midX - 12 * s, ty: rect.midY - 12 * s))
    }

    private var raster: Path {
        var p = Path()
        func linie(_ x1: CGFloat, _ y1: CGFloat, _ x2: CGFloat, _ y2: CGFloat) {
            p.move(to: CGPoint(x: x1, y: y1))
            p.addLine(to: CGPoint(x: x2, y: y2))
        }
        func kasten(_ x: CGFloat, _ y: CGFloat, _ b: CGFloat, _ h: CGFloat, _ r: CGFloat) {
            p.addRoundedRect(in: CGRect(x: x, y: y, width: b, height: h), cornerSize: CGSize(width: r, height: r))
        }
        switch art {
        case .pc:
            kasten(2, 4, 20, 13, 0.6)
            linie(12, 17, 12, 21)
            linie(8, 21, 16, 21)
        case .laptop:
            kasten(4, 5, 16, 11.5, 0.6)
            p.move(to: CGPoint(x: 1.5, y: 19))
            p.addLines([CGPoint(x: 1.5, y: 19), CGPoint(x: 22.5, y: 19), CGPoint(x: 21, y: 20.2), CGPoint(x: 3, y: 20.2)])
            p.closeSubpath()
        case .iphone:
            kasten(6, 2, 12, 20, 2)
            linie(10.5, 4.2, 13.5, 4.2)
            linie(10.5, 19.6, 13.5, 19.6)
        case .ipad:
            kasten(4, 2, 16, 20, 2)
            linie(10, 19.4, 14, 19.4)
        case .server:
            for y: CGFloat in [4, 13] {
                kasten(2, y, 20, 7, 0.6)
                linie(6, y + 3.5, 7, y + 3.5)
                linie(14, y + 3.5, 18, y + 3.5)
            }
        case .cloud:
            func bogen(_ a: (CGFloat, CGFloat), _ b: (CGFloat, CGFloat), _ z: (CGFloat, CGFloat)) {
                p.addCurve(to: CGPoint(x: z.0, y: z.1), control1: CGPoint(x: a.0, y: a.1), control2: CGPoint(x: b.0, y: b.1))
            }
            p.move(to: CGPoint(x: 6, y: 19))
            bogen((3.58, 18.88), (1.64, 16.97), (1.46, 14.56))
            bogen((1.28, 12.14), (2.93, 9.98), (5.3, 9.5))
            bogen((6.09, 6.28), (9.04, 4.05), (12.35, 4.17))
            bogen((15.67, 4.29), (18.45, 6.73), (19, 10))
            bogen((21.12, 10.57), (22.53, 12.56), (22.39, 14.75))
            bogen((22.24, 16.93), (20.57, 18.71), (18.4, 19))
            p.closeSubpath()
        case .geraet:
            kasten(4, 4, 16, 16, 2)
            linie(9, 12, 15, 12)
        case .schwarm:
            for (x, y): (CGFloat, CGFloat) in [(12, 5), (5, 18), (19, 18)] {
                p.addEllipse(in: CGRect(x: x - 3, y: y - 3, width: 6, height: 6))
            }
            linie(10.6, 7.7, 6.4, 15.3)
            linie(13.4, 7.7, 17.6, 15.3)
            linie(8, 18, 16, 18)
        }
        return p
    }
}

#Preview("Geräte") {
    HStack(spacing: 14) {
        ForEach([Geraetesymbol.Art.pc, .laptop, .iphone, .ipad, .server, .cloud, .geraet, .schwarm], id: \.self) {
            Geraetesymbol($0)
        }
    }
    .foregroundStyle(T.muted)
    .padding()
    .background(T.paper)
}
