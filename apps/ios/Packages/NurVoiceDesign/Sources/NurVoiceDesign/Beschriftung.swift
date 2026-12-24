import SwiftUI

/// The small wide capitals of every control and label (Archivo Wide 560 ·
/// 11, +0.66): the desktop `Label`.
public struct Beschriftung: View {
    let text: String
    let farbe: Color
    let stil: Stil

    public init(_ text: String, farbe: Color = T.faint, gruppe: Bool = false) {
        self.text = text
        self.farbe = farbe
        self.stil = gruppe ? .gruppe : .label
    }

    @Environment(\.imDisplay) private var imDisplay
    @Environment(\.accessibilityReduceTransparency) private var ohneTransparenz
    @Environment(\.colorSchemeContrast) private var kontrast

    @ViewBuilder
    public var body: some View {
        let beschriftet = Text(text).nvStil(stil).foregroundStyle(farbe)
        if imDisplay && !ohneTransparenz && kontrast != .increased {
            // in a display a status line glows like an indicator: a halo behind the letters
            beschriftet.shadow(color: farbe.opacity(0.2), radius: 2.5)
        } else {
            beschriftet
        }
    }
}

/// A word in capitals with a line under it: the desktop `Leise`. The hit
/// area is at least 44 pt high; pressing puts the word on `sunken`.
public struct TextknopfStyle: ButtonStyle {
    public enum Art: Sendable {
        /// Ink, underlined.
        case normal
        /// Orange, underlined: a warning ("CODE STIMMT NICHT").
        case warnung
        /// Faint, without a line: the quiet way out ("ERST MAL NUR AUFNEHMEN").
        case leise
    }

    let art: Art
    @Environment(\.isEnabled) private var isEnabled

    public init(_ art: Art = .normal) {
        self.art = art
    }

    public func makeBody(configuration: Configuration) -> some View {
        let farbe = isEnabled ? (art == .warnung ? T.signal : art == .leise ? T.faint : T.ink) : T.led
        configuration.label
            .nvStil(.label)
            .foregroundStyle(farbe)
            .padding(.bottom, 3)
            .overlay(alignment: .bottom) {
                if art != .leise {
                    Rectangle().fill(farbe).frame(height: 1)
                }
            }
            .padding(.horizontal, 4)
            .padding(.vertical, 2)
            .background {
                RoundedRectangle(cornerRadius: T.Radius.knauf)
                    .fill(configuration.isPressed ? T.sunken : .clear)
            }
            .frame(minHeight: T.treffer)
            .contentShape(Rectangle())
            .nvAnimation(T.druck, value: configuration.isPressed)
    }
}

public extension ButtonStyle where Self == TextknopfStyle {
    static var textknopf: TextknopfStyle { TextknopfStyle() }
    static func textknopf(_ art: TextknopfStyle.Art) -> TextknopfStyle { TextknopfStyle(art) }
}

/// Section title: a 6 pt square, wide capitals, a 2 pt ink rule under it.
/// Optional figure on the right ("UNTERWEGS … 2").
public struct Abschnitt: View {
    let titel: String
    let rechts: String?

    public init(_ titel: String, rechts: String? = nil) {
        self.titel = titel
        self.rechts = rechts
    }

    public var body: some View {
        // with large text the figure goes under the title before a word breaks
        ViewThatFits(in: .horizontal) {
            HStack(spacing: 10) {
                name
                Spacer(minLength: 8)
                if let rechts { Beschriftung(rechts) }
            }
            VStack(alignment: .leading, spacing: 4) {
                HStack(spacing: 10) { name }
                if let rechts { Beschriftung(rechts) }
            }
            .frame(maxWidth: .infinity, alignment: .leading)
        }
        .frame(minHeight: 30)
        .padding(.bottom, 2)
        .overlay(alignment: .bottom) {
            Rectangle().fill(T.ink).frame(height: 2)
        }
        .accessibilityElement(children: .combine)
        .accessibilityAddTraits(.isHeader)
    }

    @ViewBuilder
    private var name: some View {
        Rectangle().fill(T.ink).frame(width: 6, height: 6)
        Beschriftung(titel, farbe: T.ink, gruppe: true)
    }
}

/// A 1 pt `rule` line, the divider between rows.
public struct Linie: View {
    let dicke: CGFloat
    let farbe: Color

    public init(_ dicke: CGFloat = 1, farbe: Color = T.rule) {
        self.dicke = dicke
        self.farbe = farbe
    }

    public var body: some View {
        Rectangle().fill(farbe).frame(height: dicke).accessibilityHidden(true)
    }
}

/// A paper card with a 1 pt border and 3 pt corners.
public struct Karte<Inhalt: View>: View {
    let rand: Color
    let inhalt: Inhalt

    public init(rand: Color = T.rule, @ViewBuilder inhalt: () -> Inhalt) {
        self.rand = rand
        self.inhalt = inhalt()
    }

    public var body: some View {
        inhalt
            .background(T.paper, in: RoundedRectangle(cornerRadius: T.Radius.karte))
            .overlay(RoundedRectangle(cornerRadius: T.Radius.karte).strokeBorder(rand, lineWidth: 1))
    }
}

/// The card on top of the collection: the PC with its way, and how many
/// recordings are on their way (`n UNTERWEGS ›`). Tapping it opens `stand.`.
public struct Statuskarte: View {
    let led: Led.Farbe
    let links: String
    let rechts: String

    public init(led: Led.Farbe, links: String, rechts: String) {
        self.led = led
        self.links = links
        self.rechts = rechts
    }

    public var body: some View {
        Karte {
            ViewThatFits(in: .horizontal) {
                HStack(spacing: 8) {
                    Zustand(led, links, tinte: true)
                    Spacer(minLength: 8)
                    rechtsTeil
                }
                VStack(alignment: .leading, spacing: 6) {
                    Zustand(led, links, tinte: true)
                    rechtsTeil
                }
                .frame(maxWidth: .infinity, alignment: .leading)
            }
            .padding(.leading, 14)
            .padding(.trailing, 12)
            .padding(.vertical, 8)
            .frame(minHeight: 46)
        }
        .accessibilityElement(children: .combine)
    }

    private var rechtsTeil: some View {
        HStack(spacing: 4) {
            Beschriftung(rechts, farbe: T.ink)
            Image(systemName: "chevron.right")
                .font(.system(size: 11, weight: .medium))
                .foregroundStyle(T.faint)
                .accessibilityHidden(true)
        }
    }
}

#Preview("Text hell") {
    BeschriftungVorschau()
}

#Preview("Text dunkel") {
    BeschriftungVorschau().preferredColorScheme(.dark)
}

#Preview("Text AX") {
    BeschriftungVorschau().dynamicTypeSize(.accessibility2)
}

private struct BeschriftungVorschau: View {
    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 12) {
                Text("collection.").nvStil(.titel).foregroundStyle(T.ink)
                Statuskarte(led: .gruen, links: "werkstatt-pc", rechts: "2 on the way")
                Abschnitt("kind")
                Abschnitt("on the way", rechts: "2")
                Beschriftung("today")
                Button("send now") {}.buttonStyle(.textknopf)
                Button("code doesn’t match") {}.buttonStyle(.textknopf(.warnung))
                Button("just record for now") {}.buttonStyle(.textknopf(.leise))
                Linie()
            }
            .padding(T.Raum.rand)
        }
        .background(T.canvas)
    }
}
