import SwiftUI

extension EnvironmentValues {
    /// Inside a `Display`: Doto readouts get their unlit dots and a little
    /// phosphor, LEDs become lit lenses, small labels glow faintly. Text that
    /// is meant to be read (transcripts) ignores this.
    @Entry var imDisplay: Bool = false
}

/// The device's dark display (recorder, modem, pairing): dark in light and
/// dark mode, so everything inside is drawn with the dark tokens. It sits
/// recessed in the housing behind smoked glass: a bevelled wall (shadow at
/// the top, a lit lip at the bottom, like the openings of the stage bar),
/// a very flat reflection on the glass and a little depth in the glass.
/// Everything behind the content stays darker than a text needs, the
/// effects never lie over it.
public struct Display<Inhalt: View>: View {
    @Environment(\.colorScheme) private var schema
    @Environment(\.accessibilityReduceTransparency) private var ohneTransparenz
    @Environment(\.colorSchemeContrast) private var kontrast
    let inhalt: Inhalt

    public init(@ViewBuilder inhalt: () -> Inhalt) {
        self.inhalt = inhalt()
    }

    public var body: some View {
        // resolved here, before the dark scheme is set for the content
        let grund = Color(T.display.resolve(in: environmentFuer(schema)))
        let rand = Color(T.displayRand.resolve(in: environmentFuer(schema)))
        let form = RoundedRectangle(cornerRadius: 4)
        let kraeftig = kontrast == .increased
        inhalt
            .padding(.horizontal, 14)
            .padding(.vertical, 12)
            .frame(maxWidth: .infinity, alignment: .topLeading)
            .environment(\.colorScheme, .dark)
            .environment(\.imDisplay, true)
            .background { Glas(form: form, grund: grund, reflex: !ohneTransparenz, kraeftig: kraeftig) }
            .overlay {
                ZStack {
                    Wand(form: form, grund: grund, kraeftig: kraeftig)
                    form.strokeBorder(rand, lineWidth: 1)
                }
                .allowsHitTesting(false)
            }
    }

    private func environmentFuer(_ s: ColorScheme) -> EnvironmentValues {
        var e = EnvironmentValues()
        e.colorScheme = s
        return e
    }
}

/// The smoked glass: dark, a touch of depth (lighter in the upper middle,
/// darker at the edges), the shadow of the wall at the top, and a flat
/// reflection of the room across the upper part, at 3 %.
private struct Glas<F: Shape>: View {
    let form: F
    let grund: Color
    let reflex: Bool
    let kraeftig: Bool

    var body: some View {
        ZStack {
            form.fill(grund)
            form.fill(RadialGradient(colors: [.white.opacity(0.02), .clear, .black.opacity(0.25)],
                                     center: UnitPoint(x: 0.5, y: 0.3), startRadius: 0, endRadius: 260))
            form.fill(LinearGradient(colors: [.black.opacity(kraeftig ? 0.6 : 0.45), .clear],
                                     startPoint: .top, endPoint: UnitPoint(x: 0.5, y: 0.07)))
            if reflex {
                // no edge: the reflection fades out on its own, from the upper left
                form.fill(LinearGradient(colors: [.white.opacity(0.04), .white.opacity(0.012), .clear],
                                         startPoint: .topLeading, endPoint: UnitPoint(x: 0.7, y: 0.55)))
            }
        }
    }
}

/// The wall between the housing and the glass: a chamfer that is in shadow
/// at the top and catches light at the bottom.
private struct Wand<F: InsettableShape>: View {
    let form: F
    let grund: Color
    let kraeftig: Bool

    var body: some View {
        let b: CGFloat = 2
        let innen = form.inset(by: 1)
        ZStack {
            innen.strokeBorder(grund.mix(with: .white, by: 0.09), lineWidth: b)
            innen.strokeBorder(
                LinearGradient(stops: [
                    .init(color: .black.opacity(kraeftig ? 0.85 : 0.65), location: 0),
                    .init(color: .clear, location: 0.38),
                    .init(color: .clear, location: 0.62),
                    .init(color: .white.opacity(kraeftig ? 0.45 : 0.2), location: 1),
                ], startPoint: .top, endPoint: .bottom),
                lineWidth: b)
        }
        .drawingGroup()
    }
}

/// The display's top line: an LED and a name on the left, a word on the
/// right ("● WERKSTATT-PC ········ HEIMNETZ").
public struct DisplayKopf: View {
    let led: Led.Farbe
    let links: String
    let rechts: String

    public init(led: Led.Farbe, links: String, rechts: String) {
        self.led = led
        self.links = links
        self.rechts = rechts
    }

    public var body: some View {
        HStack(spacing: 7) {
            Led(led)
            Beschriftung(links, farbe: T.ink).lineLimit(1)
            Spacer(minLength: 8)
            Beschriftung(rechts).lineLimit(1)
        }
        .accessibilityElement(children: .combine)
    }
}

/// A line of the pager in Doto, optionally with the blinking orange cursor
/// ("KEIN PC_"). With Reduce Motion the cursor stands.
public struct PagerZeile: View {
    let text: String
    let groesse: CGFloat
    let farbe: Color
    let cursor: Bool
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    public init(_ text: String, groesse: CGFloat = 40, farbe: Color = T.ink, cursor: Bool = false) {
        self.text = text
        self.groesse = groesse
        self.farbe = farbe
        self.cursor = cursor
    }

    public var body: some View {
        HStack(alignment: .lastTextBaseline, spacing: 2) {
            DotoText(text, font: .custom(Schrift.doto, size: groesse, relativeTo: .title), farbe: farbe,
                     schein: groesse * 0.06, geist: false)
                .lineLimit(1)
                .minimumScaleFactor(0.4)
            if cursor {
                if reduceMotion {
                    strich(an: true)
                } else {
                    TimelineView(.periodic(from: .now, by: 0.53)) { ctx in
                        strich(an: Int(ctx.date.timeIntervalSinceReferenceDate / 0.53) % 2 == 0)
                    }
                }
            }
        }
        .textCase(.uppercase)
        .dynamicTypeSize(...DynamicTypeSize.accessibility2)
        .accessibilityElement(children: .ignore)
        .accessibilityLabel(text.lowercased())
    }

    private func strich(an: Bool) -> some View {
        Rectangle()
            .fill(T.signal.opacity(an ? 1 : 0))
            .frame(width: groesse * 0.45, height: max(3, groesse * 0.09))
            .padding(.bottom, groesse * 0.08)
    }
}

/// The marks on a scrolling level track: an orange line where each mark
/// sits in the time the track shows (one bar per `schrittMs`, `schritt`
/// points apart, newest on the right). Over the lanes of a conversation it
/// spans all of them: a mark is one point in time.
public struct MarkenTicks: View {
    let marken: [UInt64]
    let jetztMs: UInt64
    let schritt: CGFloat
    let schrittMs: Double

    public init(marken: [UInt64], jetztMs: UInt64, schritt: CGFloat, schrittMs: Double = 100) {
        self.marken = marken
        self.jetztMs = jetztMs
        self.schritt = schritt
        self.schrittMs = schrittMs
    }

    public var body: some View {
        Canvas { ctx, size in
            let fenster = Double(size.width / schritt) * schrittMs
            for m in marken where m <= jetztMs {
                let alter = Double(jetztMs - m)
                guard alter <= fenster else { continue }
                let x = size.width - CGFloat(alter / fenster) * size.width
                ctx.fill(Path(CGRect(x: x - 1, y: 0, width: 2, height: size.height)), with: .color(T.signal))
                ctx.fill(Path(CGRect(x: x - 3, y: 0, width: 6, height: 6)), with: .color(T.signal))
            }
        }
        .allowsHitTesting(false)
        .accessibilityHidden(true)
    }
}

/// One lamp of the modem's front: off, lit (green), waiting (yellow,
/// pulsing) or failed (orange).
public struct Lampe: Sendable, Equatable, Identifiable {
    public enum Zustand: Sendable, Equatable {
        case aus, an, wartet, fehler
    }

    public let name: String
    public let zustand: Zustand
    public var id: String { name }

    public init(_ name: String, _ zustand: Zustand) {
        self.name = name
        self.zustand = zustand
    }

    var wort: String {
        switch zustand {
        case .aus: String(localized: "off")
        case .an: String(localized: "on")
        case .wartet: String(localized: "waiting")
        case .fehler: String(localized: "error")
        }
    }
}

/// The modem's lamp row (power, camera, code, link, checked): the lamps
/// light up one after the other and tell how far a connection got, without
/// a sentence. `klein`: the row on "stand.", lamps 8 pt.
public struct Lampenreihe: View {
    let lampen: [Lampe]
    let klein: Bool
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @Environment(\.haptikAn) private var haptikAn

    public init(_ lampen: [Lampe], klein: Bool = false) {
        self.lampen = lampen
        self.klein = klein
    }

    public var body: some View {
        HStack(spacing: 0) {
            ForEach(Array(lampen.enumerated()), id: \.element.id) { i, l in
                if i > 0 {
                    Rectangle().fill(T.rule).frame(width: 1, height: klein ? 22 : 30)
                }
                VStack(spacing: klein ? 6 : 9) {
                    birne(l)
                    Text(l.name)
                        .font(.custom(Schrift.archivoWide, size: klein ? 9 : 10, relativeTo: .caption2))
                        .tracking(0.5)
                        .textCase(.uppercase)
                        .foregroundStyle(l.zustand == .aus ? T.faint : T.ink)
                        .lineLimit(1)
                        .minimumScaleFactor(0.7)
                }
                .frame(maxWidth: .infinity)
            }
        }
        .padding(.vertical, klein ? 8 : 14)
        .overlay(alignment: .top) { if !klein { Rectangle().fill(T.ink).frame(height: 2) } }
        .overlay(alignment: .bottom) { if !klein { Linie() } }
        .animation(reduceMotion ? nil : .spring(response: 0.35, dampingFraction: 0.7), value: lampen)
        // a soft tick for each lamp that lights, the success pattern when the last one does
        .onChange(of: lampen.filter { $0.zustand == .an }.count) { alt, neu in
            guard !klein, neu > alt else { return }
            HaptikGeber.shared.spiele(neu == lampen.count ? .erfolg : .lampe, an: haptikAn)
        }
        .dynamicTypeSize(...DynamicTypeSize.accessibility1)
        .accessibilityElement(children: .ignore)
        .accessibilityLabel(lampen.map { "\($0.name) \($0.wort)" }.joined(separator: ", "))
    }

    @ViewBuilder
    private func birne(_ l: Lampe) -> some View {
        let d: CGFloat = klein ? 8 : 13
        let farbe: Color = switch l.zustand {
        case .aus: T.led
        case .an: T.gruen
        case .wartet: T.gelb
        case .fehler: T.signal
        }
        Group {
            if l.zustand == .wartet && !reduceMotion {
                TimelineView(.periodic(from: .now, by: T.ledSchritt)) { ctx in
                    let stufe = Int(ctx.date.timeIntervalSinceReferenceDate / T.ledSchritt)
                    Circle().fill(farbe.opacity(0.35 + 0.65 * Double(abs(3 - stufe % 6)) / 3))
                }
            } else {
                Circle().fill(farbe)
            }
        }
        .frame(width: d, height: d)
        .background {
            if l.zustand != .aus {
                Circle().fill(farbe.opacity(0.25)).frame(width: d * 1.9, height: d * 1.9).blur(radius: 2)
            }
        }
    }
}

/// The two function keys of the recorder (SOLO | GESPRÄCH): key caps with
/// an LED, the chosen one lit orange. `gesperrt` (a recording runs): the
/// chosen key stays down, the others are dimmed, and a press only gives
/// the dull "locked" haptic. VoiceOver reads them as one segmented choice.
public struct ModusTasten<Wert: Hashable>: View {
    let titel: String
    @Binding var auswahl: Wert
    let optionen: [(Wert, String)]
    let gesperrt: Bool
    @Environment(\.haptikAn) private var haptikAn

    public init(_ titel: String, auswahl: Binding<Wert>, optionen: [(Wert, String)], gesperrt: Bool = false) {
        self.titel = titel
        self._auswahl = auswahl
        self.optionen = optionen
        self.gesperrt = gesperrt
    }

    public var body: some View {
        HStack(spacing: 8) {
            ForEach(Array(optionen.enumerated()), id: \.offset) { _, o in
                let gewaehlt = o.0 == auswahl
                Button {
                    if gesperrt {
                        HaptikGeber.shared.spiele(.gesperrt, an: haptikAn)
                    } else {
                        auswahl = o.0
                    }
                } label: {
                    TastenInhalt(o.1, led: Led(gewaehlt ? .signal : .ring), breit: true, hoehe: 44)
                }
                .buttonStyle(TasteStyle(festUnten: gesperrt && gewaehlt))
                .opacity(gesperrt && !gewaehlt ? 0.4 : 1)
            }
        }
        .dynamicTypeSize(...DynamicTypeSize.accessibility2)
        .haptik(.auswahl, trigger: auswahl)
        .accessibilityRepresentation {
            Picker(titel, selection: $auswahl) {
                ForEach(Array(optionen.enumerated()), id: \.offset) { _, o in
                    Text(o.1).tag(o.0)
                }
            }
            .pickerStyle(.segmented)
            .disabled(gesperrt)
        }
    }
}
