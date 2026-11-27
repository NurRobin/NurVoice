import SwiftUI

/// One part of a breadcrumb line: a level above the page (with the action
/// that pops back to it) or a part of the page's own label (no action).
public struct Krume: Sendable {
    public let text: String
    public let ziel: (@MainActor @Sendable () -> Void)?

    public init(_ text: String, ziel: (@MainActor @Sendable () -> Void)? = nil) {
        self.text = text
        self.ziel = ziel
    }
}

public extension EnvironmentValues {
    /// The levels above a pushed page, set by the stack that pushed it.
    @Entry var krumen: [Krume] = []
}

/// The wide-caps line above a pushed page's title: "SAMMLUNG / STAND /
/// WERKSTATT-PC". Levels with an action are ink and pop back there; the
/// page's own parts are faint. Wraps onto a second line when it must.
public struct Brotkrumen: View {
    let teile: [Krume]

    public init(_ teile: [Krume]) {
        self.teile = teile
    }

    public var body: some View {
        KrumenFluss(abstand: 8) {
            ForEach(Array(teile.enumerated()), id: \.offset) { i, k in
                // the slash travels with the part after it, so no line ends in one
                HStack(spacing: 8) {
                    if i > 0 {
                        Beschriftung("/").accessibilityHidden(true)
                    }
                    teil(k)
                }
            }
        }
        .accessibilityElement(children: .contain)
    }

    @ViewBuilder
    private func teil(_ k: Krume) -> some View {
        if let ziel = k.ziel {
            Button(action: ziel) {
                Beschriftung(k.text, farbe: T.ink)
                    // the hit area reaches 44 pt without making the line taller
                    .padding(.vertical, 14)
                    .contentShape(Rectangle())
                    .padding(.vertical, -14)
            }
            .buttonStyle(.plain)
            .accessibilityLabel("Zurück zu \(k.text)")
        } else {
            Beschriftung(k.text)
        }
    }
}

/// Lays its children out left to right and starts a new line when one
/// does not fit any more.
struct KrumenFluss: Layout {
    let abstand: CGFloat

    func sizeThatFits(proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) -> CGSize {
        let breite = proposal.width ?? .infinity
        let p = plaetze(breite, subviews)
        return CGSize(width: proposal.width ?? p.breite, height: p.hoehe)
    }

    func placeSubviews(in bounds: CGRect, proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) {
        let p = plaetze(bounds.width, subviews)
        for (s, o) in zip(subviews, p.orte) {
            s.place(at: CGPoint(x: bounds.minX + o.x, y: bounds.minY + o.y), proposal: .unspecified)
        }
    }

    private func plaetze(_ breite: CGFloat, _ subviews: Subviews) -> (orte: [CGPoint], breite: CGFloat, hoehe: CGFloat) {
        var orte: [CGPoint] = []
        var x: CGFloat = 0, y: CGFloat = 0, zeile: CGFloat = 0, weiteste: CGFloat = 0
        for s in subviews {
            let g = s.sizeThatFits(.unspecified)
            if x > 0, x + g.width > breite {
                x = 0
                y += zeile + 4
                zeile = 0
            }
            orte.append(CGPoint(x: x, y: y))
            x += g.width + abstand
            weiteste = max(weiteste, x - abstand)
            zeile = max(zeile, g.height)
        }
        return (orte, weiteste, y + zeile)
    }
}

#Preview("Krumen") {
    VStack(alignment: .leading, spacing: 20) {
        Brotkrumen([Krume("sammlung") {}, Krume("stand") {}, Krume("werkstatt-pc")])
        Brotkrumen([Krume("einstellungen") {}, Krume("08 erweitert")])
        Brotkrumen([Krume("sammlung") {}, Krume("schnipsel"), Krume("18. nov, 23:29"), Krume("0:21")])
    }
    .padding()
    .frame(width: 320)
    .background(T.paper)
}
