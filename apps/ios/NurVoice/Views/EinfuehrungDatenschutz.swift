import NurVoiceDesign
import NurVoiceKit
import SwiftUI

/// The introduction's last step, "privacy.": the few switches that
/// decide what leaves the phone and how, with their defaults, each with
/// its (i). They are the same settings as on pages 02, 03 and 08 (the
/// app settings and the core's upload rules), not copies. Skipping or
/// swiping the sheet away keeps the defaults.
struct EinfuehrungDatenschutz: View {
    @Environment(AppModel.self) private var model
    let e: Einweisung
    @State private var regeln: UploadRules?

    var body: some View {
        let r = regeln ?? UploadRules(wifiOnly: false, cellularMaxBytes: 50_000_000, pauseInLowPower: true, syncAudio: true)
        let ohneConnect = model.settings.effectiveConnectURL == nil
        ScrollView {
            VStack(alignment: .leading, spacing: 0) {
                HStack(spacing: 10) {
                    Beschriftung(String(localized: "introduction"), farbe: T.ink)
                    Spacer(minLength: 8)
                    Button("skip") { e.beenden() }
                        .buttonStyle(.textknopf(.leise))
                }
                HStack(spacing: 10) {
                    Band(fertig: e.anzahl - 1, jetzt: e.anzahl - 1, gesamt: e.anzahl)
                    Anzeige("\(e.anzahl)/\(e.anzahl)", .s, farbe: T.muted,
                            gesprochen: String(localized: "Step \(e.anzahl) of \(e.anzahl)"))
                }
                Text("privacy.")
                    .nvStil(.titel)
                    .foregroundStyle(T.ink)
                    .padding(.top, 14)
                    .accessibilityAddTraits(.isHeader)

                Abschnitt(String(localized: "what leaves the iphone")).padding(.top, 18)
                EZeile(String(localized: "only on wi-fi"), info: Erklaerung.nurWlan) {
                    schalter(String(localized: "Only on Wi-Fi"), Binding(get: { r.wifiOnly }, set: { v in
                        var neu = r
                        neu.wifiOnly = v
                        setze(neu)
                    }))
                }
                // as on pages 03 and 08: "on" only with a Connect server that carries it
                EZeile(String(localized: "bridge"), info: Erklaerung.bruecke) {
                    schalter(String(localized: "Bridge"), Binding(get: { model.settings.bridgeActive },
                                               set: { model.settings.bridgeEnabled = $0 }))
                        .disabled(ohneConnect)
                }
                EZeile(String(localized: "notices via connect"), info: Erklaerung.meldungen) {
                    schalter(String(localized: "Notices via Connect"), Binding(get: { model.settings.pushActive },
                                                               set: { model.settings.pushViaConnect = $0 }))
                        .disabled(ohneConnect)
                }
                EZeile(String(localized: "ai summary"), info: Erklaerung.kiZusammenfassung) {
                    Text("on your pc").nvStil(.klein).foregroundStyle(T.muted)
                }
                Abschnitt(String(localized: "on the phone")).padding(.top, T.Raum.abschnitt)
                EZeile(String(localized: "haptics"), info: Erklaerung.haptik) {
                    schalter(String(localized: "Haptics"), Binding(get: { model.settings.haptics }, set: { model.settings.haptics = $0 }))
                }
                Taste(String(localized: "done"), art: .primary, breit: true) { e.beenden() }
                    .padding(.top, 22)
            }
            .padding(.horizontal, T.Raum.rand)
            .padding(.top, 18)
            .padding(.bottom, 24)
        }
        .scrollBounceBehavior(.basedOnSize)
        .background(T.paper)
        .presentationDetents([.large])
        .onAppear { regeln = model.core?.uploadRules() }
    }

    private func schalter(_ name: String, _ an: Binding<Bool>) -> some View {
        Toggle(isOn: an) { EmptyView() }
            .toggleStyle(.schalter)
            .fixedSize()
            .accessibilityLabel(name)
    }

    /// The same write as page 03: the core's rules, then the queue looks again.
    private func setze(_ neu: UploadRules) {
        regeln = neu
        model.perform { try $0.setUploadRules(rules: neu) }
        Task { await model.pump() }
    }
}
