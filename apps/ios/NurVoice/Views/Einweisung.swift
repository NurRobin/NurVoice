import NurVoiceDesign
import NurVoiceKit
import Observation
import SwiftUI

/// The introduction ("introduction"): four steps on the device itself, each
/// a gesture to do once (hold, tap twice, switch the mode, turn the
/// wheel), then "privacy." with the few switches that matter. Nothing
/// is recorded; the disc, ring and haptics answer as in a real recording.
/// It runs once after the first pairing (or after "just record"),
/// `einweisungFertig`, and again from Settings › 02.
@MainActor
@Observable
final class Einweisung {
    enum Schritt: Int, CaseIterable {
        case halten, tippen, modus, rad, datenschutz
    }

    static let fertigSchluessel = "einweisungFertig"

    private(set) var schritt = Schritt.halten
    /// The current step was done; the next one follows shortly.
    private(set) var geschafft = false
    /// The ring is lit (step "tippen" after the first tap).
    private(set) var rast = false
    /// Detents turned in step "rad".
    private(set) var gedreht = 0
    /// The mode the tour started in, to see a switch.
    @ObservationIgnored var modusStart: RekorderModus?

    init() {}

    #if DEBUG
    /// A screenshot scene's introduction, at `schritt`.
    init(schritt: Schritt) {
        self.schritt = schritt
    }
    #endif

    var nummer: Int { schritt.rawValue + 1 }
    var anzahl: Int { Schritt.allCases.count }

    /// Big word in the display, and what it does.
    var text: (wort: String, heisst: String) {
        switch schritt {
        case .halten: (String(localized: "hold"), String(localized: "= snippet"))
        case .tippen: rast ? (String(localized: "tap"), String(localized: "= stop"))
            : (String(localized: "tap"), String(localized: "= latch"))
        case .modus: (String(localized: "solo | conversation"), String(localized: "alone · with others"))
        case .rad: (String(localized: "turn"), String(localized: "= scrub in the player"))
        case .datenschutz: (String(localized: "privacy"), String(localized: "= your switches"))
        }
    }

    /// The finger left the key after `dauer` seconds.
    /// Returns the haptic the disc should play.
    func losgelassen(nach dauer: TimeInterval) -> Haptik? {
        guard !geschafft else { return nil }
        switch schritt {
        case .halten:
            guard dauer >= 0.4 else { return nil }
            erledigt()
            return .loslassen
        case .tippen:
            guard dauer < RekorderGeste.tippGrenze else { return nil }
            if rast {
                rast = false
                erledigt()
                return .aufnahmeStopp
            }
            rast = true
            return .rast
        case .modus, .rad, .datenschutz:
            return nil
        }
    }

    func modus(_ m: RekorderModus) {
        guard schritt == .modus, !geschafft else { return }
        if let s = modusStart, s != m { erledigt() }
    }

    func gedreht(_ n: Int) {
        guard schritt == .rad, !geschafft else { return }
        gedreht += abs(n)
        if gedreht >= 8 { erledigt() }
    }

    private func erledigt() {
        geschafft = true
        Task { @MainActor in
            try? await Task.sleep(for: .seconds(0.9))
            weiter()
        }
    }

    private func weiter() {
        guard let naechster = Schritt(rawValue: schritt.rawValue + 1) else {
            beenden()
            return
        }
        withAnimation(T.kurve(T.dauer)) {
            schritt = naechster
            geschafft = false
            rast = false
        }
    }

    func beenden() {
        UserDefaults.standard.set(true, forKey: Self.fertigSchluessel)
        AppModel.shared.einweisung = nil
    }
}

/// The introduction in the recorder's display: INTRODUCTION and skip, the
/// step band and "1/5", the gesture as a big word and what it does, a
/// check mark once done.
struct EinweisungAnzeige: View {
    let e: Einweisung

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            HStack(spacing: 10) {
                Beschriftung(String(localized: "introduction"), farbe: T.ink)
                    .accessibilityAddTraits(.isHeader)
                Spacer(minLength: 8)
                Button("skip") { e.beenden() }
                    .buttonStyle(.textknopf(.leise))
            }
            HStack(spacing: 10) {
                Band(fertig: e.schritt.rawValue + (e.geschafft ? 1 : 0), jetzt: e.schritt.rawValue,
                     gesamt: e.anzahl)
                Anzeige("\(e.nummer)/\(e.anzahl)", .s, farbe: T.muted,
                        gesprochen: String(localized: "Step \(e.nummer) of \(e.anzahl)"))
            }
            Spacer(minLength: 6)
            HStack(alignment: .lastTextBaseline, spacing: 10) {
                PagerZeile(e.text.wort, groesse: 44, farbe: e.geschafft ? T.gruen : T.ink, cursor: !e.geschafft)
                if e.geschafft {
                    Image(systemName: "checkmark")
                        .font(.system(size: 22, weight: .bold))
                        .foregroundStyle(T.gruen)
                        .transition(.scale.combined(with: .opacity))
                        .accessibilityLabel("completed")
                }
            }
            Beschriftung(e.text.heisst, farbe: T.ink, gruppe: true)
                .padding(.top, 6)
            Spacer(minLength: 6)
        }
        .animation(T.kurve(T.dauer), value: e.geschafft)
        .accessibilityElement(children: .contain)
    }
}
