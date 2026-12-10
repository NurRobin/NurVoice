import SwiftUI

/// An 8 pt LED. Status is shown by LEDs instead of icons; the state is
/// always also said in words (next to it, or as its accessibility label).
public struct Led: View {
    public enum Farbe: Sendable {
        /// Orange: records, selected, error.
        case signal
        /// Waiting, working.
        case gelb
        /// Ready, saved, paired.
        case gruen
        /// Off (grey).
        case aus
        /// Only a ring: an unselected radio, nothing there yet.
        case ring
    }

    public enum Verhalten: Sendable {
        case steht
        /// Breathes in eight 300 ms steps while something records.
        case atmet
        /// Flashes three times, then stands: an error.
        case blinkt
    }

    let farbe: Farbe
    let verhalten: Verhalten
    let wort: String?
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @Environment(\.imDisplay) private var imDisplay
    @State private var seit = Date()

    /// `wort` is what VoiceOver says; `nil` hides the LED from VoiceOver
    /// (use that when the word stands right next to it).
    public init(_ farbe: Farbe, _ verhalten: Verhalten = .steht, wort: String? = nil) {
        self.farbe = farbe
        self.verhalten = verhalten
        self.wort = wort
    }

    public var body: some View {
        Group {
            if verhalten == .steht || reduceMotion {
                punkt(hell: 1)
            } else if verhalten == .blinkt {
                // six steps, then it stands and the timeline has no more dates
                TimelineView(.explicit((0...6).map { seit.addingTimeInterval(Double($0) * T.ledSchritt) })) { ctx in
                    punkt(hell: helligkeit(at: ctx.date))
                }
            } else {
                TimelineView(.periodic(from: seit, by: T.ledSchritt)) { ctx in
                    punkt(hell: helligkeit(at: ctx.date))
                }
            }
        }
        .frame(width: 8, height: 8)
        .background {
            if verhalten == .atmet && farbe == .signal && !imDisplay {
                Circle().fill(T.signal.opacity(0.22)).frame(width: 14, height: 14)
            }
        }
        .accessibilityElement()
        .accessibilityLabel(wort ?? "")
        .accessibilityHidden(wort == nil)
        .onChange(of: verhalten) { seit = .now }
    }

    private func helligkeit(at date: Date) -> Double {
        let stufe = Int(date.timeIntervalSince(seit) / T.ledSchritt)
        switch verhalten {
        case .steht: return 1
        case .atmet: return 0.3 + 0.7 * Double(abs(4 - stufe % 8)) / 4
        case .blinkt: return stufe < 6 ? (stufe % 2 == 0 ? 0.12 : 1) : 1
        }
    }

    @ViewBuilder
    private func punkt(hell: Double) -> some View {
        switch farbe {
        case .ring:
            Circle().strokeBorder(T.led, lineWidth: 1)
        case .signal where imDisplay, .gelb where imDisplay, .gruen where imDisplay, .aus where imDisplay:
            // behind the glass: a lens with a hotspot and a little halo on the plate
            Oeffnung(form: Circle(), farbe: farbe == .aus ? nil : Self.licht(farbe), staerke: hell,
                     glatt: verhalten != .blinkt, groesse: 8, hof: 3.5, fase: 0.5)
        default:
            Circle().fill(Self.farbe(farbe).opacity(hell))
        }
    }

    /// The colour of the LED's light (green is the brighter LED green).
    static func licht(_ f: Farbe) -> Color {
        f == .gruen ? T.ledGruen : farbe(f)
    }

    public static func farbe(_ f: Farbe) -> Color {
        switch f {
        case .signal: T.signal
        case .gelb: T.gelb
        case .gruen: T.gruen
        case .aus, .ring: T.led
        }
    }
}

/// Three LEDs, one lit, walking every 300 ms: something works or waits.
/// With Reduce Motion all three stand lit.
public struct Lauflicht: View {
    let farbe: Color
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @Environment(\.imDisplay) private var imDisplay

    public init(farbe: Color = T.gelb) {
        self.farbe = farbe
    }

    public var body: some View {
        Group {
            if reduceMotion {
                punkte(lit: nil)
            } else {
                TimelineView(.periodic(from: .now, by: T.ledSchritt)) { ctx in
                    punkte(lit: Int(ctx.date.timeIntervalSinceReferenceDate / T.ledSchritt) % 3)
                }
            }
        }
        .accessibilityHidden(true)
    }

    private func punkte(lit: Int?) -> some View {
        HStack(spacing: 4) {
            ForEach(0..<3, id: \.self) { i in
                if imDisplay {
                    Oeffnung(form: Circle(), farbe: lit == nil || lit == i ? farbe : nil, huschend: true, groesse: 6, hof: 2.5,
                             fase: 0.4)
                } else {
                    Circle()
                        .fill(lit == nil || lit == i ? farbe : T.led)
                        .frame(width: 6, height: 6)
                }
            }
        }
    }
}

/// An LED followed by its word in capitals: "● WARTET AUF WLAN".
public struct Zustand: View {
    let farbe: Led.Farbe
    let verhalten: Led.Verhalten
    let text: String
    let tinte: Bool

    /// `tinte`: the word in ink instead of faint (it is the current state).
    public init(_ farbe: Led.Farbe, _ text: String, verhalten: Led.Verhalten = .steht, tinte: Bool = false) {
        self.farbe = farbe
        self.verhalten = verhalten
        self.text = text
        self.tinte = tinte
    }

    public var body: some View {
        HStack(spacing: 7) {
            Led(farbe, verhalten)
            Beschriftung(text, farbe: tinte ? T.ink : T.faint)
        }
        .accessibilityElement(children: .combine)
    }
}

#Preview("LEDs hell") {
    LedVorschau()
}

#Preview("LEDs dunkel") {
    LedVorschau().preferredColorScheme(.dark)
}

private struct LedVorschau: View {
    var body: some View {
        VStack(alignment: .leading, spacing: 16) {
            HStack(spacing: 16) {
                Led(.signal, wort: "active")
                Led(.gelb, wort: "waiting")
                Led(.gruen, wort: "ready")
                Led(.aus, wort: "off")
                Led(.ring, wort: "not chosen")
            }
            Zustand(.signal, "recording now", verhalten: .atmet, tinte: true)
            Zustand(.signal, "failed", verhalten: .blinkt)
            Zustand(.gelb, "waiting for wi-fi")
            Zustand(.gruen, "werkstatt-pc · home network")
            HStack(spacing: 10) { Lauflicht(); Beschriftung("transcribing …") }
        }
        .padding()
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .background(T.canvas)
    }
}
