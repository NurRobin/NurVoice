import SwiftUI

/// A round skip key beside the jog wheel, built like the disc: a paper cap
/// with grooves and an ink rim standing on an ink base, sinking onto it
/// while pressed. The arrow runs the way the wheel turns for that
/// direction (back: anticlockwise) around the seconds.
public struct Sprungtaste: View {
    let vor: Bool
    let sekunden: Int
    let action: () -> Void

    public init(vor: Bool, sekunden: Int = 15, action: @escaping () -> Void) {
        self.vor = vor
        self.sekunden = sekunden
        self.action = action
    }

    public var body: some View {
        Button(action: action) {
            Text(verbatim: "\(sekunden)")
                .font(.custom(Schrift.archivoWide, size: 13, relativeTo: .footnote))
                .monospacedDigit()
                .dynamicTypeSize(...DynamicTypeSize.xLarge)
        }
        .buttonStyle(SprungtastenStil(vor: vor))
        .accessibilityLabel(vor ? String(localized: "\(sekunden) seconds forward") : String(localized: "\(sekunden) seconds back"))
    }
}

private struct SprungtastenStil: ButtonStyle {
    let vor: Bool
    @Environment(\.isEnabled) private var isEnabled
    @Environment(\.haptikAn) private var haptikAn

    func makeBody(configuration: Configuration) -> some View {
        let unten = configuration.isPressed
        GeometryReader { g in
            let d = min(g.size.width, g.size.height)
            let hub: CGFloat = 3
            let k = d - hub
            ZStack {
                Circle().fill(T.ink)
                    .frame(width: k, height: k)
                    .offset(y: hub / 2)
                ZStack {
                    Circle().fill(T.paper)
                    ForEach([0.86, 0.93], id: \.self) { f in
                        Circle().stroke(T.rule, lineWidth: 0.5).frame(width: k * f, height: k * f)
                    }
                    Pfeil()
                        .stroke(T.ink, style: StrokeStyle(lineWidth: 1.6, lineCap: .butt))
                        .frame(width: k * 0.56, height: k * 0.56)
                        .overlay { Pfeilspitze().fill(T.ink).frame(width: k * 0.56, height: k * 0.56) }
                        .scaleEffect(x: vor ? -1 : 1)
                    configuration.label
                        .foregroundStyle(T.ink)
                        .offset(y: 0.5)
                    Circle().strokeBorder(T.ink, lineWidth: 1.5)
                }
                .frame(width: k, height: k)
                .offset(y: unten ? hub / 2 - 0.5 : -hub / 2)
                .shadow(color: .black.opacity(unten ? 0.05 : 0.14), radius: unten ? 1 : 4, y: unten ? 0 : 2)
            }
            .frame(width: d, height: d)
            .position(x: g.size.width / 2, y: g.size.height / 2)
        }
        .aspectRatio(1, contentMode: .fit)
        .compositingGroup()
        .opacity(isEnabled ? 1 : 0.4)
        .contentShape(Circle())
        .nvAnimation(T.druck, value: unten)
        .onChange(of: configuration.isPressed) { _, down in
            if down { HaptikGeber.shared.spiele(.taste, an: haptikAn) }
        }
    }
}

/// The back arrow's arc: from the upper left anticlockwise round to the
/// top, leaving a gap at the upper left. Angles in screen terms (y down).
private enum Bogen {
    static let anfang = 205.0
    static let ende = -80.0

    static func punkt(_ grad: Double, in r: CGRect) -> CGPoint {
        let a = grad * .pi / 180
        return CGPoint(x: r.midX + cos(a) * r.width / 2, y: r.midY + sin(a) * r.height / 2)
    }
}

private struct Pfeil: Shape {
    func path(in r: CGRect) -> Path {
        var p = Path()
        let schritte = 48
        for i in 0...schritte {
            let g = Bogen.anfang + (Bogen.ende - Bogen.anfang) * Double(i) / Double(schritte)
            let q = Bogen.punkt(g, in: r)
            if i == 0 { p.move(to: q) } else { p.addLine(to: q) }
        }
        return p
    }
}

private struct Pfeilspitze: Shape {
    func path(in r: CGRect) -> Path {
        let h = r.width * 0.26
        let a = Bogen.ende * .pi / 180
        let wurzel = Bogen.punkt(Bogen.ende, in: r)
        // anticlockwise tangent and the outward radius at the arc's end
        let t = CGPoint(x: sin(a), y: -cos(a))
        let n = CGPoint(x: cos(a), y: sin(a))
        let spitze = CGPoint(x: wurzel.x + t.x * h * 0.75, y: wurzel.y + t.y * h * 0.75)
        var p = Path()
        p.move(to: spitze)
        p.addLine(to: CGPoint(x: wurzel.x + n.x * h * 0.42, y: wurzel.y + n.y * h * 0.42))
        p.addLine(to: CGPoint(x: wurzel.x - n.x * h * 0.42, y: wurzel.y - n.y * h * 0.42))
        p.closeSubpath()
        return p
    }
}

#Preview("Sprungtasten") {
    HStack(spacing: 24) {
        Sprungtaste(vor: false) {}.frame(width: 60)
        Sprungtaste(vor: true) {}.frame(width: 60)
    }
    .padding(30)
    .background(T.paper)
}
