import NurVoiceDesign
import NurVoiceKit
import SwiftUI

/// The modem's display head: the brand on the left, the clock on the
/// right, like a pager.
struct ModemKopf: View {
    var body: some View {
        HStack {
            Beschriftung("nurvoice")
            Spacer(minLength: 8)
            TimelineView(.everyMinute) { ctx in
                Anzeige(Clock.compact(ctx.date), .s,
                        farbe: T.faint)
            }
            .accessibilityHidden(true)
        }
        .frame(minHeight: 22)
    }
}

/// The lamps of a pairing, as far as it got. `fehlerBei` turns the lamp
/// where it failed orange.
enum ModemLampen {
    enum Stand: Int { case strom = 1, kamera, code, link, geprueft }

    static func reihe(an: Stand?, wartet: Stand? = nil, fehlerBei: Stand? = nil) -> [Lampe] {
        let namen: [(Stand, String)] = [(.strom, String(localized: "power")), (.kamera, String(localized: "camera")),
                                        (.code, "code"), (.link, "link"), (.geprueft, String(localized: "verified"))]
        return namen.map { s, name in
            if s == fehlerBei { return Lampe(name, .fehler) }
            if s == wartet { return Lampe(name, .wartet) }
            return Lampe(name, (an?.rawValue ?? 0) >= s.rawValue ? .an : .aus)
        }
    }
}

/// The record tab before a PC is paired: the modem. Its display says
/// "KEIN PC_" with a blinking cursor, only STROM is lit, and the one key
/// scans the PC's QR code. After the pairing the display reads LINK OK
/// and becomes the recorder's display (`geraet`).
struct ModemFront: View {
    let geraet: Namespace.ID
    let linkOK: Bool
    let nurAufnehmen: () -> Void
    /// The first tap on "cloud": the consent. Without a cloud in this build
    /// the key is not there and the first screen is the modem it was.
    let ueberCloud: () -> Void
    @Environment(AppModel.self) private var model
    @Environment(\.dynamicTypeSize) private var typeSize

    var body: some View {
        let inhalt = VStack(alignment: .leading, spacing: 12) {
            Display {
                VStack(alignment: .leading, spacing: 0) {
                    ModemKopf()
                    Spacer(minLength: 8)
                    if linkOK {
                        PagerZeile("link ok", groesse: 46, farbe: T.gruen)
                            .transition(.opacity)
                        Beschriftung("\(model.routeName) · \(model.routeWort)", farbe: T.ink)
                            .padding(.top, 10)
                    } else {
                        PagerZeile(String(localized: "no pc"), groesse: 46, cursor: true)
                        Beschriftung(String(localized: "only on the iphone"), farbe: T.ink)
                            .padding(.top, 10)
                    }
                    Spacer(minLength: 8)
                }
            }
            .frame(height: T.displayHoehe)
            .matchedGeometryEffect(id: "display", in: geraet)

            Lampenreihe(linkOK ? ModemLampen.reihe(an: .geprueft) : ModemLampen.reihe(an: .strom))

            Spacer(minLength: 12)

            if model.cloudWaehlbar {
                HStack(spacing: 14) {
                    Taste("cloud", art: .primary, symbol: "cloud", breit: true, hoehe: 47, action: ueberCloud)
                    InfoKnopf("cloud", Erklaerung.cloud(processor: model.cloud.processor))
                }
            }
            // where the QR code comes from: on the PC, not on this phone
            VStack(alignment: .leading, spacing: 4) {
                Beschriftung(String(localized: "at the pc"))
                Text("settings › devices › pair iphone")
                    .nvStil(.klein)
                    .foregroundStyle(T.muted)
                    .fixedSize(horizontal: false, vertical: true)
            }
            Taste(model.cloudWaehlbar ? String(localized: "own pc") : String(localized: "scan qr code"),
                  art: model.cloudWaehlbar ? .normal : .primary, symbol: "qrcode", breit: true, hoehe: 47) {
                model.showPairing = true
            }
            Button("just record", action: nurAufnehmen)
                .buttonStyle(.textknopf(.leise))
                .frame(maxWidth: .infinity)
        }
        .padding(.horizontal, T.Raum.rand)
        .padding(.top, 8)
        .padding(.bottom, 12)
        .animation(T.kurve(T.dauer), value: linkOK)

        if typeSize.isAccessibilitySize {
            ScrollView { inhalt }
        } else {
            inhalt
        }
    }
}
