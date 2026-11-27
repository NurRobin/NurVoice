import SwiftUI

/// A slider that rests on marks (desktop `Regler`): the marks' words above
/// small ticks, a 2 pt track filled orange up to the knob, and a square
/// paper knob with an ink notch. Snaps to the nearest mark and gives the
/// selection haptic on every mark. VoiceOver sees an adjustable element.
public struct Regler<Wert: Hashable>: View {
    let titel: String
    @Binding var auswahl: Wert
    let stufen: [(wert: Wert, text: String)]
    @Environment(\.isEnabled) private var isEnabled

    /// `titel` names the value for VoiceOver.
    public init(_ titel: String, auswahl: Binding<Wert>, stufen: [(wert: Wert, text: String)]) {
        self.titel = titel
        self._auswahl = auswahl
        self.stufen = stufen
    }

    private var index: Int {
        stufen.firstIndex { $0.wert == auswahl } ?? 0
    }

    private func anteil(_ i: Int) -> CGFloat {
        stufen.count > 1 ? CGFloat(i) / CGFloat(stufen.count - 1) : 0
    }

    public var body: some View {
        VStack(spacing: 6) {
            GeometryReader { g in
                let w = g.size.width
                ZStack(alignment: .leading) {
                    ForEach(stufen.indices, id: \.self) { i in
                        let f = anteil(i)
                        Text(stufen[i].text)
                            .font(.custom(Schrift.archivoWide, size: 10, relativeTo: .caption2))
                            .tracking(0.6)
                            .textCase(.uppercase)
                            .foregroundStyle(i == index ? T.ink : T.faint)
                            .fixedSize()
                            .alignmentGuide(.leading) { d in d.width * f - w * f }
                    }
                }
                .frame(width: w, alignment: .leading)
            }
            .frame(height: 14)
            .dynamicTypeSize(...DynamicTypeSize.accessibility1)

            GeometryReader { g in
                let w = g.size.width
                let x = anteil(index) * w
                ZStack(alignment: .leading) {
                    Rectangle().fill(T.rule).frame(height: 2)
                    Rectangle().fill(isEnabled ? T.signal : T.led).frame(width: x, height: 2)
                    ForEach(stufen.indices, id: \.self) { i in
                        Rectangle().fill(T.faint)
                            .frame(width: 1, height: 6)
                            .offset(x: min(w - 1, anteil(i) * w), y: -5)
                    }
                    RoundedRectangle(cornerRadius: T.Radius.knauf)
                        .fill(T.paper)
                        .overlay(RoundedRectangle(cornerRadius: T.Radius.knauf).strokeBorder(T.ink, lineWidth: 1))
                        .overlay(Rectangle().fill(T.ink).frame(width: 1, height: 10))
                        .frame(width: 14, height: 22)
                        .offset(x: min(max(0, x - 7), w - 14))
                }
                .frame(height: 30)
                .contentShape(Rectangle())
                .gesture(
                    DragGesture(minimumDistance: 0)
                        .onChanged { v in
                            guard isEnabled, stufen.count > 1, w > 0 else { return }
                            let f = min(1, max(0, v.location.x / w))
                            let i = Int((f * CGFloat(stufen.count - 1)).rounded())
                            if stufen[i].wert != auswahl { auswahl = stufen[i].wert }
                        }
                )
                .nvAnimation(T.schnell, value: index)
            }
            .frame(height: 30)
        }
        .opacity(isEnabled ? 1 : 0.5)
        .frame(minHeight: T.treffer)
        .haptik(.auswahl, trigger: auswahl)
        .accessibilityElement()
        .accessibilityLabel(titel)
        .accessibilityValue(stufen[index].text)
        .accessibilityAdjustableAction { richtung in
            guard isEnabled else { return }
            switch richtung {
            case .increment: if index + 1 < stufen.count { auswahl = stufen[index + 1].wert }
            case .decrement: if index > 0 { auswahl = stufen[index - 1].wert }
            @unknown default: break
            }
        }
    }
}

#Preview("Regler hell") {
    ReglerVorschau()
}

#Preview("Regler dunkel") {
    ReglerVorschau().preferredColorScheme(.dark)
}

private struct ReglerVorschau: View {
    @State private var mb = 20

    var body: some View {
        VStack {
            Regler("Grenze für Mobilfunk", auswahl: $mb,
                   stufen: [(5, "5"), (10, "10"), (20, "20"), (50, "50"), (100, "100"), (0, "∞")])
        }
        .padding(T.Raum.rand)
        .background(T.paper)
    }
}
