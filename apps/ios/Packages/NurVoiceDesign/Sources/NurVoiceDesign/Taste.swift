import SwiftUI

/// A key cap on its base (the desktop `Taste` and `Hub`): paper cap with a
/// 1 pt ink border standing 3 pt above an ink base; it sinks onto the base
/// while pressed. `primary` is the orange key. `quittiert` turns border and
/// base green for a moment after the action worked ("KOPIERT").
public struct TasteStyle: ButtonStyle {
    public enum Art: Sendable {
        case normal
        case primary
    }

    let art: Art
    let quittiert: Bool
    let festUnten: Bool
    @Environment(\.isEnabled) private var isEnabled
    @Environment(\.haptikAn) private var haptikAn

    /// `festUnten`: the cap stays down (a key locked in its position).
    public init(_ art: Art = .normal, quittiert: Bool = false, festUnten: Bool = false) {
        self.art = art
        self.quittiert = quittiert
        self.festUnten = festUnten
    }

    public func makeBody(configuration: Configuration) -> some View {
        let unten = configuration.isPressed || festUnten
        let primary = art == .primary && !quittiert
        let kappe = unten ? T.ink : primary ? T.signal : T.paper
        let schrift = unten ? T.paper : primary ? T.onSignal : T.ink
        let sockel = quittiert ? T.gruen : T.ink
        let shape = RoundedRectangle(cornerRadius: T.Radius.taste)
        configuration.label
            .foregroundStyle(schrift)
            .frame(minHeight: T.treffer - 3)
            .background(kappe, in: shape)
            .overlay(shape.strokeBorder(quittiert ? T.gruen : T.ink, lineWidth: 1))
            .offset(y: unten ? 3 : 0)
            .padding(.bottom, 3)
            .background(alignment: .bottom) {
                shape.fill(sockel).padding(.top, 3)
            }
            .compositingGroup()
            .opacity(isEnabled ? 1 : 0.4)
            .contentShape(Rectangle())
            .nvAnimation(T.druck, value: unten)
            .onChange(of: configuration.isPressed) { _, down in
                if down && !festUnten { HaptikGeber.shared.spiele(.taste, an: haptikAn) }
            }
    }
}

public extension ButtonStyle where Self == TasteStyle {
    static var taste: TasteStyle { TasteStyle() }
    static func taste(_ art: TasteStyle.Art, quittiert: Bool = false) -> TasteStyle {
        TasteStyle(art, quittiert: quittiert)
    }
}

/// What a key shows: its word in capitals, optionally an LED or a symbol
/// before it, and on two-line keys a sentence under a thin line.
public struct TastenInhalt: View {
    let titel: String
    let unter: String?
    let led: Led?
    let symbol: String?
    let breit: Bool
    let gross: Bool
    let hoehe: CGFloat?

    /// `breit`: fills the width. `gross`: the large record key (13 pt word).
    /// `hoehe`: minimum height of the cap (one-line keys are 41 pt).
    public init(_ titel: String, unter: String? = nil, led: Led? = nil, symbol: String? = nil,
                breit: Bool = false, gross: Bool = false, hoehe: CGFloat? = nil) {
        self.titel = titel
        self.unter = unter
        self.led = led
        self.symbol = symbol
        self.breit = breit
        self.gross = gross
        self.hoehe = hoehe
    }

    public var body: some View {
        Group {
            if let unter {
                VStack(alignment: .leading, spacing: 0) {
                    kopf
                    Rectangle().fill(.foreground.opacity(0.25)).frame(height: 1)
                        .padding(.top, gross ? 12 : 7)
                        .padding(.bottom, 6)
                    Text(unter)
                        .font(.custom(Schrift.archivo300, size: 12, relativeTo: .caption))
                        .opacity(0.75)
                        .multilineTextAlignment(.leading)
                        .fixedSize(horizontal: false, vertical: true)
                }
                .padding(.horizontal, 12)
                .padding(.top, gross ? 13 : 9)
                .padding(.bottom, 8)
                .frame(maxWidth: breit ? .infinity : nil, alignment: .leading)
            } else {
                kopf
                    .padding(.horizontal, 16)
                    .frame(maxWidth: breit ? .infinity : nil)
            }
        }
        .frame(minHeight: hoehe)
        .accessibilityElement(children: .ignore)
        .accessibilityLabel(unter.map { "\(titel), \($0)" } ?? titel)
    }

    private var kopf: some View {
        HStack(spacing: 8) {
            if let led { led }
            if let symbol {
                Image(systemName: symbol).font(.system(size: 13, weight: .semibold))
            }
            Text(titel)
                .font(gross ? .custom(Schrift.archivoWide, size: 13, relativeTo: .footnote) : Stil.label.font)
                .tracking(gross ? 0.9 : Stil.label.tracking)
                .textCase(.uppercase)
                .lineLimit(1)
                .minimumScaleFactor(0.8)
        }
    }
}

/// A key with its action: `Taste("koppeln", art: .primary) { … }`.
public struct Taste: View {
    let inhalt: TastenInhalt
    let art: TasteStyle.Art
    let quittiert: Bool
    let action: () -> Void

    public init(_ titel: String, unter: String? = nil, art: TasteStyle.Art = .normal, led: Led? = nil,
                symbol: String? = nil, breit: Bool = false, gross: Bool = false, hoehe: CGFloat? = nil,
                quittiert: Bool = false, action: @escaping () -> Void) {
        self.inhalt = TastenInhalt(titel, unter: unter, led: led, symbol: symbol, breit: breit, gross: gross,
                                   hoehe: hoehe)
        self.art = art
        self.quittiert = quittiert
        self.action = action
    }

    public var body: some View {
        Button(action: action) { inhalt }
            .buttonStyle(TasteStyle(art, quittiert: quittiert))
            .dynamicTypeSize(...DynamicTypeSize.accessibility2)
    }
}

/// A key cap that is not a button: the stage of the first run (IPHONE ─○─ PC).
public struct Kappe: View {
    let text: String

    public init(_ text: String) {
        self.text = text
    }

    public var body: some View {
        let shape = RoundedRectangle(cornerRadius: T.Radius.taste)
        Beschriftung(text, farbe: T.ink)
            .padding(.horizontal, 12)
            .frame(minHeight: 33)
            .background(T.paper, in: shape)
            .overlay(shape.strokeBorder(T.ink, lineWidth: 1))
            .padding(.bottom, 3)
            .background(alignment: .bottom) { shape.fill(T.ink).padding(.top, 3) }
            .dynamicTypeSize(...DynamicTypeSize.accessibility2)
    }
}

#Preview("Tasten hell") {
    TastenVorschau()
}

#Preview("Tasten dunkel") {
    TastenVorschau().preferredColorScheme(.dark)
}

#Preview("Tasten AX") {
    TastenVorschau().dynamicTypeSize(.accessibility2)
}

private struct TastenVorschau: View {
    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 14) {
                Taste("qr-code scannen", art: .primary, symbol: "qrcode", breit: true) {}
                Taste("aufnehmen", unter: "lange notiz · startet sofort", art: .primary,
                      led: Led(.aus), breit: true, gross: true) {}
                HStack(spacing: 10) {
                    Taste("marke", unter: "setzt bei 04:31", breit: true) {}
                    Taste("eilig", unter: "sofort an den pc", led: Led(.ring), breit: true) {}
                }
                Taste("stopp", unter: "sichern und an den pc senden", art: .primary,
                      symbol: "stop.fill", breit: true) {}
                HStack {
                    Kappe("iphone")
                    Taste("jetzt senden") {}
                    Taste("kopiert", led: Led(.gruen), quittiert: true) {}
                    Taste("aus") {}.disabled(true)
                }
            }
            .padding(T.Raum.rand)
        }
        .background(T.canvas)
    }
}
