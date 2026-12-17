import SwiftUI

public enum Stadium: Equatable {
    case aus, aktiv, fortschritt(Double), fertig, fehler
}

/// The four stages of a recording (microphone, phone, cloud, PC) as stamped
/// openings in the display's front plate with an LED behind a milky diffuser:
/// unlit they are dull plastic, lit they glow with a hotspot and a little
/// light on the plate around. Meant for the bottom line of `Display`, which
/// is dark in both modes.
public struct StadienLeiste: View {
    let mikro: Stadium
    let handy: Stadium
    let wolke: Stadium
    let pc: Stadium
    let wolkeTipp: (() -> Void)?
    let pcTipp: (() -> Void)?
    let tippHinweis: String?

    /// `wolkeTipp` / `pcTipp`: a tap on that stage opens where it is set up.
    public init(mikro: Stadium, handy: Stadium, wolke: Stadium, pc: Stadium,
                wolkeTipp: (() -> Void)? = nil, pcTipp: (() -> Void)? = nil, tippHinweis: String? = nil) {
        self.tippHinweis = tippHinweis
        self.wolkeTipp = wolkeTipp
        self.pcTipp = pcTipp
        self.mikro = mikro
        self.handy = handy
        self.wolke = wolke
        self.pc = pc
    }

    public var body: some View {
        HStack(spacing: 0) {
            stadium(.mikro, label: "Microphone", zustand: mikro, farbe: T.signal)
            stadium(.handy, label: "Phone", zustand: handy, farbe: T.gelb)
            stadium(.wolke, label: "Cloud", zustand: wolke, farbe: T.gelb, tipp: wolkeTipp)
            stadium(.monitor, label: "PC", zustand: pc, farbe: T.gelb, tipp: pcTipp)
        }
        .frame(maxWidth: .infinity)
        .dynamicTypeSize(...T.Stadien.hoechste)
    }

    @ViewBuilder
    private func stadium(_ art: Piktogramm, label: LocalizedStringKey, zustand: Stadium, farbe: Color,
                         tipp: (() -> Void)? = nil) -> some View {
        let symbol = StadiumSymbol(art: art, label: label, zustand: zustand, farbe: farbe)
        if let tipp {
            Button(action: tipp) {
                // the hit area grows past the symbol, the layout does not
                symbol.contentShape(Rectangle().inset(by: -max(0, (T.treffer - T.Stadien.feld) / 2)))
            }
            .buttonStyle(.plain)
            .accessibilityHint(tippHinweis ?? "")
            .frame(maxWidth: .infinity)
        } else {
            symbol.frame(maxWidth: .infinity)
        }
    }
}

private struct StadiumSymbol: View {
    let art: Piktogramm
    let label: LocalizedStringKey
    let zustand: Stadium
    let farbe: Color
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @Environment(\.colorSchemeContrast) private var kontrast
    @ScaledMetric(relativeTo: .body) private var symbolGroesse = T.Stadien.symbol
    @ScaledMetric(relativeTo: .body) private var feld = T.Stadien.feld
    @ScaledMetric(relativeTo: .body) private var lampe = T.Stadien.lampe
    @ScaledMetric(relativeTo: .body) private var hof = T.Stadien.hof
    @ScaledMetric(relativeTo: .body) private var fase = T.Stadien.fase

    private var wert: Text {
        switch zustand {
        case .aus: Text("Not started")
        case .aktiv: Text("Active")
        case .fortschritt(let p): Text("\(Int(max(0, min(1, p)) * 100)) percent")
        case .fertig: Text("Done")
        case .fehler: Text("Error")
        }
    }

    var body: some View {
        ZStack {
            symbol
            if zustand == .fehler { kontrolllampe }
        }
        .frame(width: feld, height: feld)
        .accessibilityElement(children: .ignore)
        .accessibilityLabel(Text(label))
        .accessibilityValue(wert)
    }

    /// One opening for every state, so a change lights or darkens the lamp
    /// (warming up, afterglow) instead of swapping one opening for another.
    private var symbol: some View {
        let form = PiktogrammForm(art: art, kraeftig: kontrast == .increased)
        let licht = lampe(zustand)
        return oeffnung(form, farbe: licht.farbe, staerke: licht.staerke, fuellung: licht.fuellung, bewegung: licht.bewegung)
    }

    private func lampe(_ z: Stadium) -> (farbe: Color?, staerke: Double, fuellung: Double?, bewegung: Bewegung) {
        switch z {
        case .aus:
            (nil, 1, nil, .ruhig)
        case .aktiv:
            (farbe, 1, nil, reduceMotion ? .ruhig : (art == .handy ? .blinken : .puls))
        case .fortschritt(let p):
            (farbe, 1, p, .ruhig)
        case .fertig:
            // done stands calm: dimmer than something that works
            (T.ledGruen, 0.85, nil, .ruhig)
        case .fehler:
            (T.fehlerlicht, 1, nil, .ruhig)
        }
    }

    private func oeffnung<F: Shape>(_ form: F, farbe: Color?, staerke: Double = 1, fuellung: Double? = nil,
                                    bewegung: Bewegung = .ruhig, groesse: CGFloat? = nil, hof: CGFloat? = nil) -> some View {
        Oeffnung(form: form, farbe: farbe, staerke: staerke, fuellung: fuellung, bewegung: bewegung,
                 groesse: groesse ?? symbolGroesse, hof: hof ?? self.hof, fase: fase)
    }

    /// A small red pilot lamp beside the symbol, with a "!" cut out of its lens.
    private var kontrolllampe: some View {
        ZStack {
            oeffnung(Circle(), farbe: T.fehlerlicht, groesse: lampe, hof: hof * 0.6)
            VStack(spacing: lampe * 0.07) {
                Capsule().frame(width: lampe * 0.17, height: lampe * 0.36)
                Circle().frame(width: lampe * 0.17)
            }
            .foregroundStyle(T.display)
        }
        .offset(x: feld * 0.375, y: -feld * 0.28)
    }
}
