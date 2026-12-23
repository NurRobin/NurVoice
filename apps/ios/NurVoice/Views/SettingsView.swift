import LocalAuthentication
import NurVoiceDesign
import NurVoiceKit
import SwiftUI
import UIKit

/// "settings.": the desktop's numbered rail as a list. Each entry
/// pushes one page ("03 / 10", title, sections with setting rows).
struct SettingsView: View {
    @Environment(AppModel.self) private var model
    @AppStorage("rekorderModus") private var modus = RekorderModus.solo
    @Environment(\.dynamicTypeSize) private var typeSize
    @Environment(\.horizontalSizeClass) private var weite
    @State private var audioBytes: UInt64?
    @State private var breite: CGFloat = 0

    private var breit: Bool { weite == .regular }

    /// Room for the devices and one of them side by side.
    private var zweispaltig: Bool { breite >= 1000 && !typeSize.isAccessibilitySize }

    var body: some View {
        @Bindable var model = model
        NavigationStack(path: $model.settingsPath) {
            ScrollView {
                VStack(alignment: .leading, spacing: 0) {
                    if breit { SpaltenTitel(String(localized: "settings.")) }
                    Linie(2, farbe: T.ink)
                    ForEach(Seite.allCases) { seite in
                        NavigationLink(value: EinstellungsZiel.seite(seite)) {
                            RailZeile(seite: seite) { wert(seite) }
                        }
                        .buttonStyle(.zeile)
                    }
                    Beschriftung("nurvoice \(Self.version) · \(UIDevice.current.model.lowercased())")
                        .padding(.top, 18)
                }
                .padding(.horizontal, T.Raum.rand)
                .padding(.top, 8)
                .padding(.bottom, 24)
            }
            .lesespalte()
            .background(T.canvas)
            .navigationTitle("settings.")
            .navigationBarTitleDisplayMode(breit ? .inline : .large)
            .toolbar {
                // in a wide window the title stands over its column, not in the bar
                if breit { ToolbarItem(placement: .principal) { Color.clear.frame(width: 1, height: 1) } }
            }
            .navigationDestination(for: EinstellungsZiel.self) { ziel in
                Group {
                    switch ziel {
                    case .seite(let s): s.ansicht
                    case .geraet(let id):
                        if model.geraet(id) != nil {
                            GeraetDetail(id: id)
                        } else {
                            // removed meanwhile, here or on another device
                            Color.clear.onAppear { model.schliesse(geraet: id) }
                        }
                    case .verbindung(let device):
                        if let node = model.allNodes.first(where: { $0.device == device }) {
                            NodeDetail(node: node, kopf: String(localized: "connection"))
                        }
                    case .konflikte: ConflictsView()
                    }
                }
                .environment(\.krumen, model.krumen(einstellungen: ziel))
            }
            .onAppear { audioBytes = (try? model.core?.storageOverview())?.audioBytes }
        }
        .onGeometryChange(for: CGFloat.self) { $0.size.width } action: { breite = $0 }
        .onChange(of: zweispaltig) { _, an in
            var ohne = Transaction()
            ohne.disablesAnimations = true
            withTransaction(ohne) { model.setzeZweispaltig(an) }
        }
    }

    static var version: String {
        Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String ?? "–"
    }

    @ViewBuilder
    private func wert(_ seite: Seite) -> some View {
        switch seite {
        case .geraete:
            if model.cloudIstWeg || (model.cloudOffered && model.cloud.enabled && model.cloudLine.kind != .unavailable
                && !model.nodes.contains(where: \.active)) {
                RailWert(String(localized: "cloud"))
            } else {
                RailWert(model.nodes.first(where: \.active)?.name ?? model.nodes.first?.name ?? String(localized: "no pc"))
            }
        case .aufnahme: RailWert(modus.titel)
        case .uebertragung: RailWert((model.core?.uploadRules().wifiOnly ?? false) ? String(localized: "wi-fi only") : String(localized: "cellular too"))
        case .erkennung: RailWert(Sprache.name(model.settings.language))
        case .speicher: RailWert(audioBytes.map { Format.bytes($0) } ?? "")
        case .schutz: RailWert(model.settings.appLock ? Schutz.wort : String(localized: "off"))
        case .erlaubnisse:
            let n = model.erlaubnisse.fehlend
            if n > 0 {
                HStack(spacing: 7) {
                    Led(.signal)
                    Beschriftung(String(localized: "\(n) missing"), farbe: T.signal)
                }
            } else {
                RailWert(String(localized: "all set"))
            }
        case .erweitert: RailWert(model.settings.effectiveConnectURL != nil ? "connect" : "")
        case .lizenzen, .rueckmeldung: EmptyView()
        }
    }
}

/// The settings pages, numbered as on the desktop.
enum Seite: Int, CaseIterable, Hashable, Identifiable {
    case geraete = 1, aufnahme, uebertragung, erkennung, speicher, schutz, erlaubnisse, erweitert, lizenzen, rueckmeldung

    var id: Int { rawValue }
    var nummer: String { String(format: "%02d", rawValue) }

    var titel: String {
        switch self {
        case .geraete: String(localized: "devices")
        case .aufnahme: String(localized: "recording")
        case .uebertragung: String(localized: "transfer")
        case .erkennung: String(localized: "recognition")
        case .speicher: String(localized: "storage")
        case .schutz: String(localized: "protection")
        case .erlaubnisse: String(localized: "permissions")
        case .erweitert: String(localized: "advanced")
        case .lizenzen: String(localized: "licenses")
        case .rueckmeldung: String(localized: "feedback")
        }
    }

    var symbol: String {
        switch self {
        case .geraete: "desktopcomputer"
        case .aufnahme: "mic"
        case .uebertragung: "arrow.up.to.line"
        case .erkennung: "waveform"
        case .speicher: "cylinder"
        case .schutz: "lock"
        case .erlaubnisse: "checkmark.shield"
        case .erweitert: "globe"
        case .lizenzen: "doc.text"
        case .rueckmeldung: "text.bubble"
        }
    }

    @MainActor @ViewBuilder
    var ansicht: some View {
        switch self {
        case .geraete: GeraeteSeite()
        case .aufnahme: AufnahmeSeite()
        case .uebertragung: UebertragungSeite()
        case .erkennung: ErkennungSeite()
        case .speicher: SpeicherSeite()
        case .schutz: SchutzSeite()
        case .erlaubnisse: ErlaubnisseSeite()
        case .erweitert: ErweitertSeite()
        case .lizenzen: LizenzenView()
        case .rueckmeldung: RueckmeldungSeite()
        }
    }
}

/// What the settings tab's stack can show.
enum EinstellungsZiel: Hashable {
    case seite(Seite)
    /// An own device's page, by device id.
    case geraet(String)
    /// How this device reaches a paired PC.
    case verbindung(String)
    case konflikte
}

// MARK: - building blocks

/// One rail entry: number, line symbol, name, value, chevron. At
/// accessibility sizes the value goes under the name.
private struct RailZeile<Wert: View>: View {
    let seite: Seite
    let wert: Wert
    @Environment(\.dynamicTypeSize) private var typeSize
    @ScaledMetric(relativeTo: .body) private var spalte: CGFloat = 30

    init(seite: Seite, @ViewBuilder wert: () -> Wert) {
        self.seite = seite
        self.wert = wert()
    }

    var body: some View {
        HStack(spacing: 0) {
            Beschriftung(seite.nummer)
                .frame(width: spalte, alignment: .leading)
            Image(systemName: seite.symbol)
                .font(.system(size: 17, weight: .light))
                .foregroundStyle(T.ink)
                .frame(width: spalte, alignment: .leading)
                .accessibilityHidden(true)
            if typeSize.isAccessibilitySize {
                VStack(alignment: .leading, spacing: 2) {
                    name
                    wert
                }
                .frame(maxWidth: .infinity, alignment: .leading)
            } else {
                name
                Spacer(minLength: 8)
                wert
            }
            Image(systemName: "chevron.right")
                .font(.system(size: 13, weight: .regular))
                .foregroundStyle(T.faint)
                .frame(width: 16, alignment: .trailing)
                .accessibilityHidden(true)
        }
        .padding(.vertical, 8)
        .frame(minHeight: 52)
        .overlay(alignment: .bottom) { Linie() }
        .accessibilityElement(children: .combine)
    }

    private var name: some View {
        Text(seite.titel)
            .nvStil(.textName)
            .foregroundStyle(T.ink)
    }
}

private struct RailWert: View {
    let text: String

    init(_ text: String) { self.text = text }

    var body: some View {
        Text(text)
            .nvStil(.klein)
            .foregroundStyle(T.faint)
            .lineLimit(1)
    }
}

/// A settings page: the breadcrumbs ("SETTINGS / 03 TRANSFER",
/// the levels above tappable), the title with a period, then the
/// sections, on paper.
struct EinstellungsSeite<Inhalt: View>: View {
    let kopf: String
    let titel: String
    let inhalt: Inhalt

    init(_ seite: Seite, @ViewBuilder inhalt: () -> Inhalt) {
        self.init(kopf: "\(seite.nummer) \(seite.titel)", titel: seite.titel, inhalt: inhalt)
    }

    /// `kopf`: the page's own last crumb (a PC's name, "conflicts").
    init(kopf: String, titel: String, @ViewBuilder inhalt: () -> Inhalt) {
        self.kopf = kopf
        self.titel = titel
        self.inhalt = inhalt()
    }

    var body: some View {
        SeitenInhalt(kopf: kopf, titel: titel) { EmptyView() } inhalt: { inhalt }
            .seitenrahmen(titel)
    }
}

/// The scrolling part of a page without the navigation bar, so that two of
/// them can stand side by side. `rechts` stands beside the title, or under
/// it where the width does not hold both.
struct SeitenInhalt<Rechts: View, Inhalt: View>: View {
    let kopf: String
    let titel: String
    let rechts: Rechts
    let inhalt: Inhalt
    @Environment(\.krumen) private var krumen
    @Environment(\.seitenrand) private var rand

    init(kopf: String, titel: String, @ViewBuilder rechts: () -> Rechts, @ViewBuilder inhalt: () -> Inhalt) {
        self.kopf = kopf
        self.titel = titel
        self.rechts = rechts()
        self.inhalt = inhalt()
    }

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 0) {
                Brotkrumen(krumen + [Krume(kopf)])
                ViewThatFits(in: .horizontal) {
                    HStack(spacing: T.Raum.x4) {
                        ueberschrift
                        Spacer(minLength: 0)
                        rechts
                    }
                    VStack(alignment: .leading, spacing: T.Raum.x3) {
                        ueberschrift
                        rechts
                    }
                }
                .padding(.top, 8)
                inhalt
            }
            .padding(.horizontal, rand)
            .padding(.bottom, 32)
            .frame(maxWidth: T.Raum.spalte + 2 * rand, alignment: .leading)
            .frame(maxWidth: .infinity)
        }
        #if DEBUG
        .defaultScrollAnchor(SampleData.active == .schwarmUnten ? .bottom : nil)
        #endif
        .background(T.paper)
        .toggleStyle(.schalter)
        .tint(T.signal)
    }

    private var ueberschrift: some View {
        Text(verbatim: "\(titel).")
            .nvStil(.titel)
            .foregroundStyle(T.ink)
            .accessibilityAddTraits(.isHeader)
    }
}

extension View {
    /// The navigation bar of a page whose title stands large in the page.
    func seitenrahmen(_ titel: String) -> some View {
        navigationTitle(titel)
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                // the title stands large in the page, not again in the bar
                ToolbarItem(placement: .principal) { Color.clear.frame(width: 1, height: 1) }
            }
    }
}

extension EnvironmentValues {
    /// Side margin of a page's content.
    @Entry var seitenrand: CGFloat = T.Raum.rand
}

/// A section title with the page's spacing above it.
struct SeitenAbschnitt: View {
    let titel: String
    let rechts: String?

    init(_ titel: String, rechts: String? = nil) {
        self.titel = titel
        self.rechts = rechts
    }

    var body: some View {
        Abschnitt(titel, rechts: rechts).padding(.top, T.Raum.abschnitt)
    }
}

/// A switch for the right side of an `EZeile`.
struct Schalter: View {
    let name: String
    @Binding var an: Bool

    init(_ name: String, an: Binding<Bool>) {
        self.name = name
        self._an = an
    }

    var body: some View {
        Toggle(isOn: $an) { EmptyView() }
            .toggleStyle(.schalter)
            .fixedSize()
            .accessibilityLabel(name)
    }
}

/// "● saved" next to the setting that changed last, for a moment.
@MainActor
@Observable
final class Gesichert {
    private(set) var schluessel: String?
    @ObservationIgnored private var task: Task<Void, Never>?

    func melden(_ k: String) {
        schluessel = k
        AccessibilityNotification.Announcement(String(localized: "saved")).post()
        task?.cancel()
        task = Task { [weak self] in
            try? await Task.sleep(for: .seconds(2.5))
            guard !Task.isCancelled else { return }
            self?.schluessel = nil
        }
    }

    func ist(_ k: String) -> Bool { schluessel == k }
}

extension AppModel {
    /// A binding to one app setting that reports "saved" after a change.
    func einstellung<V>(_ kp: WritableKeyPath<AppSettings, V>, _ g: Gesichert, _ key: String) -> Binding<V> {
        Binding(get: { self.settings[keyPath: kp] }, set: { v in
            self.settings[keyPath: kp] = v
            g.melden(key)
        })
    }
}

enum Sprache {
    static var alle: [(wert: String, text: String)] {
        [("de", String(localized: "german")), ("en", String(localized: "english"))]
    }

    static func name(_ code: String) -> String {
        alle.first { $0.wert == code }?.text ?? code
    }
}

enum Schutz {
    /// "face id", "touch id" or "passcode", whatever unlocks this phone.
    static var wort: String {
        let c = LAContext()
        _ = c.canEvaluatePolicy(.deviceOwnerAuthenticationWithBiometrics, error: nil)
        switch c.biometryType {
        case .faceID: return "face id"
        case .touchID: return "touch id"
        case .opticID: return "optic id"
        default: return String(localized: "passcode")
        }
    }
}

// MARK: - the way to a paired PC

/// A paired PC: how it is reached, make it the active one, unpair it.
struct NodeDetail: View {
    @Environment(AppModel.self) private var model
    @Environment(\.dismiss) private var dismiss
    let node: PairedNode
    /// The page's own crumb, where its name stands in the ones above already.
    var kopf: String?
    @State private var confirmUnpair = false
    @State private var ziel: Ownership?

    var body: some View {
        EinstellungsSeite(kopf: kopf ?? (node.active ? String(localized: "\(node.name) · active") : node.name), titel: node.name) {
            SeitenAbschnitt("pc")
            EZeile(String(localized: "paired")) {
                Wert(Date(timeIntervalSince1970: Double(node.pairedMs) / 1000)
                    .formatted(.dateTime.day().month().year()))
            }
            ForEach(node.addrs, id: \.self) { a in
                EZeile(String(localized: "address")) { Wert(a, mono: true) }
            }
            if let fp = node.tlsSha256 {
                EZeile(String(localized: "certificate"), info: Erklaerung.zertifikat) { Wert(Fingerprint.short(fp), mono: true) }
            }
            if let id = node.irohId {
                EZeile("iroh", info: Erklaerung.iroh) { Wert(String(id.prefix(12)) + "…", mono: true) }
            }
            if node.bridge {
                EZeile(String(localized: "bridge"), info: Erklaerung.bruecke) { Wert(String(localized: "yes")) }
            }
            if let c = node.connectUrl {
                EZeile("connect") { Wert(c, mono: true) }
            }
            if node.active, let r = model.route {
                EZeile(String(localized: "route")) { Wert(r.wort) }
                ForEach(r.tried, id: \.self) { t in
                    let w = TriedWay(t)
                    EZeile(w.way.isEmpty ? String(localized: "tried") : w.way, hinweis: w.route) {
                        Zustand(.signal, w.reason.isEmpty ? String(localized: "failed") : w.reason)
                    }
                }
            }

            SeitenAbschnitt(String(localized: "actions"))
            if !node.active && node.own == true {
                EZeile(String(localized: "use as active pc")) {
                    Button("use") {
                        model.perform { try $0.setActiveNode(device: node.device) }
                        Task { await model.connect() }
                    }
                    .buttonStyle(.textknopf)
                }
            }
            EZeile(String(localized: "unpair")) {
                Button("unpair") { confirmUnpair = true }
                    .buttonStyle(.textknopf(.warnung))
            }
            if node.own == true {
                EZeile(String(localized: "whose machine?")) {
                    Button("someone else’s machine") { ziel = .foreign }
                        .buttonStyle(.textknopf)
                }
                .modifier(ZuordnungAendern(id: node.device, name: node.name, bisher: .mine, ziel: $ziel))
            }
        }
        .confirmationDialog("Unpair \(node.name)?", isPresented: $confirmUnpair, titleVisibility: .visible) {
            Button("Unpair", role: .destructive) {
                model.perform { try $0.unpair(device: node.device) }
                dismiss()
            }
        }
    }
}

/// A value on the right of a row, muted, selectable when it is an address.
struct Wert: View {
    let text: String
    let mono: Bool

    init(_ text: String, mono: Bool = false) {
        self.text = text
        self.mono = mono
    }

    var body: some View {
        Text(text)
            .font(mono ? .footnote.monospaced() : Stil.klein.font)
            .foregroundStyle(T.muted)
            .multilineTextAlignment(.trailing)
            .textSelection(.enabled)
    }
}

// MARK: - 02 recording

private struct AufnahmeSeite: View {
    @Environment(AppModel.self) private var model
    @AppStorage("rekorderModus") private var modus = RekorderModus.solo
    @AppStorage("scheibenBild") private var bild = ScheibenBild.spirale
    @State private var g = Gesichert()

    var body: some View {
        EinstellungsSeite(.aufnahme) {
            SeitenAbschnitt(String(localized: "recorder"))
            EZeile(String(localized: "mode"), info: Erklaerung.modus, gesichert: g.ist("modus"), linie: false) { EmptyView() }
            Optionen(String(localized: "Mode"), auswahl: Binding(get: { modus }, set: { modus = $0; g.melden("modus") }),
                     optionen: RekorderModus.allCases.map { ($0, $0.titel) })
                .padding(.bottom, 10)
                .overlay(alignment: .bottom) { Linie() }
            EZeile(String(localized: "introduction")) {
                Taste(String(localized: "start")) {
                    model.einweisung = Einweisung()
                    model.tab = .record
                }
            }

            SeitenAbschnitt(String(localized: "disc"))
            EZeile(String(localized: "picture"), gesichert: g.ist("scheibe"), linie: false) { EmptyView() }
            Optionen(String(localized: "Disc picture"), auswahl: Binding(get: { bild }, set: { bild = $0; g.melden("scheibe") }),
                     optionen: ScheibenBild.allCases.map { ($0, $0.titel) })
                .padding(.bottom, 10)
                .overlay(alignment: .bottom) { Linie() }

            SeitenAbschnitt(String(localized: "appearance"))
            EZeile(String(localized: "time"), gesichert: g.ist("uhr"), linie: false) { EmptyView() }
            Optionen(String(localized: "Time format"), auswahl: model.einstellung(\.clock, g, "uhr"),
                     optionen: [(ClockStyle.automatic, String(localized: "automatic")), (.h24, "24 h"), (.h12, "12 h")])
                .padding(.bottom, 10)
                .overlay(alignment: .bottom) { Linie() }

            SeitenAbschnitt(String(localized: "feedback"))
            EZeile(String(localized: "haptics"), gesichert: g.ist("haptik")) {
                Schalter(String(localized: "Haptics"), an: model.einstellung(\.haptics, g, "haptik"))
            }
        }
    }
}

// MARK: - 03 transfer

private struct UebertragungSeite: View {
    @Environment(AppModel.self) private var model
    @State private var rules: UploadRules?
    @State private var g = Gesichert()

    /// The cellular limit's marks in bytes; 0 is "no limit".
    private static let grenzen: [(wert: UInt64, text: String)] =
        [(5, "5"), (10, "10"), (20, "20"), (50, "50"), (100, "100")].map { ($0.0 * 1_000_000, $0.1) } + [(0, "∞")]

    private static var tage: [(wert: UInt32, text: String)] {
        [(7, String(localized: "7 days")), (30, String(localized: "30 days")), (90, String(localized: "90 days")),
         (365, String(localized: "1 year"))]
    }

    var body: some View {
        let r = rules ?? UploadRules(wifiOnly: false, cellularMaxBytes: 50_000_000, pauseInLowPower: true, syncAudio: true)
        EinstellungsSeite(.uebertragung) {
            SeitenAbschnitt(String(localized: "when"))
            EZeile(String(localized: "only on wi-fi"), info: Erklaerung.nurWlan, gesichert: g.ist("wlan")) {
                Schalter(String(localized: "Only on Wi-Fi"), an: bind(r, \.wifiOnly, "wlan"))
            }
            VStack(alignment: .leading, spacing: 14) {
                EZeile(String(localized: "cellular limit"), info: Erklaerung.mobilfunkGrenze, gesichert: g.ist("grenze"),
                       linie: false) {
                    Anzeige(Self.grenzeText(Self.naechste(r.cellularMaxBytes)), .m,
                            farbe: r.wifiOnly ? T.faint : T.ink)
                }
                Regler(String(localized: "Cellular limit"), auswahl: Binding(
                    get: { Self.naechste(r.cellularMaxBytes) },
                    set: { v in setze(r, \.cellularMaxBytes, v, "grenze") }
                ), stufen: Self.grenzen)
                .disabled(r.wifiOnly)
                .padding(.bottom, 14)
            }
            .overlay(alignment: .bottom) { Linie() }
            EZeile(String(localized: "pause in low power mode"), gesichert: g.ist("strom")) {
                Schalter(String(localized: "Pause in Low Power Mode"), an: bind(r, \.pauseInLowPower, "strom"))
            }

            SeitenAbschnitt(String(localized: "route"))
            EZeile(String(localized: "bridge"), info: Erklaerung.bruecke, gesichert: g.ist("bruecke")) {
                BrueckenSchalter(g: g)
            }

            SeitenAbschnitt("audio")
            EZeile(String(localized: "audio to the pc"), gesichert: g.ist("audio")) {
                Schalter(String(localized: "Audio to the PC"), an: bind(r, \.syncAudio, "audio"))
            }
            VStack(alignment: .leading, spacing: 4) {
                EZeile(String(localized: "keep audio on the iphone"), gesichert: g.ist("tage"),
                       linie: false) {
                    EmptyView()
                }
                Optionen(String(localized: "Audio on the iPhone"), auswahl: Binding(
                    get: { Self.naechsterTag(model.settings.keepAudioDays) },
                    set: { model.settings.keepAudioDays = $0; g.melden("tage") }
                ), optionen: Self.tage)
                .padding(.bottom, 8)
            }
            .overlay(alignment: .bottom) { Linie() }
        }
        .onAppear { rules = model.core?.uploadRules() }
    }

    static func naechste(_ bytes: UInt64) -> UInt64 {
        if bytes == 0 { return 0 }
        return grenzen.dropLast().min { abs(Double($0.wert) - Double(bytes)) < abs(Double($1.wert) - Double(bytes)) }!.wert
    }

    static func naechsterTag(_ d: UInt32) -> UInt32 {
        tage.min { abs(Int($0.wert) - Int(d)) < abs(Int($1.wert) - Int(d)) }!.wert
    }

    static func grenzeText(_ bytes: UInt64) -> String {
        bytes == 0 ? "∞" : "\(bytes / 1_000_000) MB"
    }

    private func bind(_ r: UploadRules, _ kp: WritableKeyPath<UploadRules, Bool>, _ key: String) -> Binding<Bool> {
        Binding(get: { r[keyPath: kp] }, set: { v in setze(r, kp, v, key) })
    }

    private func setze<V>(_ r: UploadRules, _ kp: WritableKeyPath<UploadRules, V>, _ v: V, _ key: String) {
        var neu = r
        neu[keyPath: kp] = v
        rules = neu
        g.melden(key)
        model.perform { try $0.setUploadRules(rules: neu) }
        Task { await model.pump() }
    }
}

// MARK: - 04 recognition

private struct ErkennungSeite: View {
    @Environment(AppModel.self) private var model
    @State private var g = Gesichert()

    var body: some View {
        EinstellungsSeite(.erkennung) {
            SeitenAbschnitt(String(localized: "language"))
            EZeile(String(localized: "language"), gesichert: g.ist("sprache"), linie: false) { EmptyView() }
            Optionen(String(localized: "Language"), auswahl: model.einstellung(\.language, g, "sprache"), optionen: Sprache.alle)
                .padding(.bottom, 8)
                .overlay(alignment: .bottom) { Linie() }

            SeitenAbschnitt(String(localized: "on the iphone"))
            EZeile(String(localized: "preview transcript on the iphone"), info: Erklaerung.vorab, gesichert: g.ist("vorab")) {
                Schalter(String(localized: "Preview transcript"), an: model.einstellung(\.previewTranscript, g, "vorab"))
            }
        }
    }
}

// MARK: - 06 protection

private struct SchutzSeite: View {
    @Environment(AppModel.self) private var model
    @State private var g = Gesichert()

    var body: some View {
        EinstellungsSeite(.schutz) {
            SeitenAbschnitt(String(localized: "lock"))
            EZeile(String(localized: "lock with \(Schutz.wort)"), gesichert: g.ist("sperre")) {
                Schalter(String(localized: "Lock with \(Schutz.wort)"), an: model.einstellung(\.appLock, g, "sperre"))
            }
        }
    }
}

// MARK: - 07 permissions

private struct ErlaubnisseSeite: View {
    @Environment(AppModel.self) private var model

    var body: some View {
        let e = model.erlaubnisse
        EinstellungsSeite(.erlaubnisse) {
            SeitenAbschnitt(String(localized: "required"))
            ForEach(Erlaubnisse.Art.allCases.filter(\.noetig)) { zeile($0, e) }
            SeitenAbschnitt(String(localized: "when needed"))
            ForEach(Erlaubnisse.Art.allCases.filter { !$0.noetig }) { zeile($0, e) }
            Taste(String(localized: "system settings"), symbol: "arrow.up.forward.app") { Erlaubnisse.systemEinstellungen() }
                .padding(.top, 18)
        }
        .task { await e.pruefen() }
    }

    private func zeile(_ art: Erlaubnisse.Art, _ e: Erlaubnisse) -> some View {
        let stand = e.stand(art)
        return EZeile(art.name) {
            HStack(spacing: 14) {
                Zustand(stand == .erlaubt ? .gruen : stand == .fehlt ? (art.noetig ? .signal : .gelb) : .ring,
                        stand.wort, tinte: stand == .fehlt)
                if stand != .erlaubt {
                    Button(stand == .offen && art != .liveActivities ? "allow" : "change") {
                        Task { await e.anfragen(art) }
                    }
                    .buttonStyle(.textknopf)
                }
            }
        }
    }
}

// MARK: - 08 advanced

private struct ErweitertSeite: View {
    @Environment(AppModel.self) private var model
    @State private var connectURL = ""
    @State private var relayURL = ""
    @State private var g = Gesichert()

    var body: some View {
        EinstellungsSeite(.erweitert) {
            SeitenAbschnitt("connect")
            Feld(String(localized: "address"), platzhalter: "https://…", text: $connectURL, gesichert: g.ist("connect"),
                 info: Erklaerung.connect)
            EZeile(String(localized: "notices via connect"), info: Erklaerung.meldungen, gesichert: g.ist("push")) {
                // on only with a server to send them: a switch that shows
                // "on" without one would promise what does not happen
                Schalter(String(localized: "Notices via Connect"), an: Binding(
                    get: { model.pushAn },
                    set: { model.settings.pushViaConnect = $0; g.melden("push") }
                ))
                .disabled(model.settings.effectiveConnectURL == nil)
            }
            if model.pushAn {
                PushZeile()
            }
            EZeile(String(localized: "bridge"), info: Erklaerung.bruecke, gesichert: g.ist("bruecke")) {
                BrueckenSchalter(g: g)
            }

            SeitenAbschnitt("relay")
            EZeile("relay", info: Erklaerung.relay, gesichert: g.ist("relay"), linie: false) { EmptyView() }
            VStack(alignment: .leading, spacing: 0) {
                ForEach(RelayChoice.allCases) { c in
                    let gewaehlt = model.settings.relay == c
                    Button {
                        model.settings.relay = c
                        g.melden("relay")
                    } label: {
                        HStack(spacing: 10) {
                            Led(gewaehlt ? .signal : .ring)
                            Text(c.title.lowercased())
                                .nvStil(gewaehlt ? .textName : .text)
                                .foregroundStyle(gewaehlt ? T.ink : T.muted)
                            Spacer(minLength: 0)
                        }
                        .frame(minHeight: T.treffer)
                        .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .accessibilityAddTraits(gewaehlt ? [.isSelected] : [])
                }
            }
            .haptik(.auswahl, trigger: model.settings.relay)
            .padding(.bottom, 6)
            .overlay(alignment: .bottom) { Linie() }
            if model.settings.relay == .custom {
                Feld(String(localized: "relay address"), platzhalter: "https://…", text: $relayURL, gesichert: g.ist("relayurl"))
            }

            SeitenAbschnitt(String(localized: "this iphone"))
            EZeile(String(localized: "device id")) {
                Wert(String(model.core?.deviceId().prefix(8) ?? "–"), mono: true)
            }
        }
        .onAppear {
            // the server in use, also when it comes from the PC or the build
            connectURL = model.settings.effectiveConnectURL ?? ""
            relayURL = model.settings.customRelayURL ?? ""
        }
        // fields take effect when the typing pauses, not on return
        .task(id: connectURL) {
            try? await Task.sleep(for: .milliseconds(800))
            guard !Task.isCancelled else { return }
            let neu = AppSettings.normalizedURL(connectURL)
            guard neu != nil || connectURL.isEmpty else { return }
            // the fallback typed back in, or the field emptied: no own server
            let eigene = neu == AppSettings.normalizedURL(model.settings.fallbackConnectURL) ? nil : neu
            if eigene != model.settings.connectURL {
                model.settings.connectURL = eigene
                g.melden("connect")
            }
        }
        .task(id: relayURL) {
            try? await Task.sleep(for: .milliseconds(800))
            guard !Task.isCancelled else { return }
            let neu = AppSettings.normalizedURL(relayURL)
            if neu != model.settings.customRelayURL, neu != nil || relayURL.isEmpty {
                model.settings.customRelayURL = neu
                g.melden("relayurl")
            }
        }
    }
}

/// Where the push registration stands: at Connect, and at the active PC.
private struct PushZeile: View {
    @Environment(AppModel.self) private var model

    var body: some View {
        let (led, wort, grund) = stand
        EZeile("push", hinweis: grund) {
            Zustand(led, wort, tinte: true)
        }
    }

    private var stand: (Led.Farbe, String, String?) {
        switch model.pushStand {
        case .angemeldet: (.gruen, String(localized: "registered"), nil)
        case .pcOffen: (.gelb, String(localized: "pc not reached"), nil)
        case .nichtAngemeldet(let grund): (.gelb, String(localized: "not registered"), grund)
        case .abgelehnt(let grund): (.signal, String(localized: "refused by the pc"), grund)
        case .unbekannt:
            model.settings.pushHandle == nil ? (.aus, String(localized: "not registered"), nil)
                : (.gelb, String(localized: "pc not reached"), nil)
        }
    }
}

/// The bridge switch (03 transfer and 08 advanced): on only while it
/// can carry anything, that is with a Connect server known.
private struct BrueckenSchalter: View {
    @Environment(AppModel.self) private var model
    let g: Gesichert

    var body: some View {
        Schalter(String(localized: "Bridge"), an: Binding(
            get: { model.settings.bridgeActive },
            set: { model.settings.bridgeEnabled = $0; g.melden("bruecke") }
        ))
        .disabled(model.settings.effectiveConnectURL == nil)
    }
}

/// A text field as a setting row: the name above, the field on a line.
private struct Feld: View {
    let name: String
    let platzhalter: String
    @Binding var text: String
    let gesichert: Bool
    let info: String?

    init(_ name: String, platzhalter: String, text: Binding<String>, gesichert: Bool, info: String? = nil) {
        self.name = name
        self.platzhalter = platzhalter
        self._text = text
        self.gesichert = gesichert
        self.info = info
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 10) {
                Text(name).nvStil(.textName).foregroundStyle(T.ink)
                if let info { InfoKnopf(name, info) }
                if gesichert { Zustand(.gruen, String(localized: "saved")) }
            }
            TextField(platzhalter, text: $text)
                .keyboardType(.URL)
                .textInputAutocapitalization(.never)
                .autocorrectionDisabled()
                .font(.body.monospaced())
                .foregroundStyle(T.ink)
                .accessibilityLabel(name)
        }
        .padding(.vertical, 13)
        .overlay(alignment: .bottom) { Linie() }
        .nvAnimation(T.dauer, value: gesichert)
    }
}

// MARK: - 09 licenses

/// The licences of what is bundled besides NurVoice's own code: the fonts
/// (OFL, with the full text from the bundle) and where the Rust libraries'
/// licences are listed.
struct LizenzenView: View {
    private var ofl: String {
        Bundle.main.url(forResource: "OFL", withExtension: "txt")
            .flatMap { try? String(contentsOf: $0, encoding: .utf8) } ?? ""
    }

    var body: some View {
        EinstellungsSeite(.lizenzen) {
            SeitenAbschnitt("app")
            EZeile("nurvoice") { Wert(String(localized: "AGPL 3.0 or later")) }
            SeitenAbschnitt(String(localized: "libraries"))
            EZeile(String(localized: "rust libraries")) { Wert("THIRD-PARTY-LICENSES.md", mono: true) }
            SeitenAbschnitt(String(localized: "fonts"))
            ForEach(["Archivo (200, 250, 300, 350, 450)", "Archivo Wide (560)", "Doto (700)"], id: \.self) { f in
                EZeile(f) { Wert("OFL 1.1") }
            }
            Text(verbatim: ofl)
                .font(.footnote.monospaced())
                .foregroundStyle(T.muted)
                .textSelection(.enabled)
                .padding(.top, 16)
        }
    }
}

// MARK: - 10 feedback

private struct RueckmeldungSeite: View {
    @State private var attach = false
    @State private var preview = ""
    @Environment(AppModel.self) private var model
    @State private var kopiert = false

    private var build: String {
        Bundle.main.object(forInfoDictionaryKey: "CFBundleVersion") as? String ?? "–"
    }

    private var infos: String {
        let id = model.core?.deviceId().prefix(8) ?? "–"
        // the cloud's bucket tag finds this phone again in the logs; it is
        // not shown anywhere, only in the text that goes into a report
        let cloud = model.core?.cloudSupportLabel().map { " · \($0)" } ?? ""
        return "NurVoice \(SettingsView.version) (\(build)) · iOS \(UIDevice.current.systemVersion) · \(id)\(cloud)"
    }

    var body: some View {
        EinstellungsSeite(.rueckmeldung) {
            SeitenAbschnitt("version")
            EZeile("nurvoice") { Wert("\(SettingsView.version) (\(build))") }
            EZeile("ios") { Wert(UIDevice.current.systemVersion) }
            EZeile(String(localized: "device id")) { Wert(String(model.core?.deviceId().prefix(8) ?? "–"), mono: true) }
            if !preview.isEmpty {
                EZeile(String(localized: "Last recording timeline")) {
                    Schalter(String(localized: "Last recording timeline"), an: $attach)
                }
                if attach { Text(preview).font(.footnote.monospacedDigit()).frame(maxWidth: .infinity, alignment: .leading) }
            }
            Taste(kopiert ? String(localized: "copied") : String(localized: "copy info"), led: kopiert ? Led(.gruen) : nil, breit: true,
                  quittiert: kopiert) {
                UIPasteboard.general.string = infos + (attach ? "\n\n" + preview : "")
                kopiert = true
            }
            .padding(.top, 18)
            .haptik(.erfolg, trigger: kopiert)
        }
        .onChange(of: attach) { kopiert = false }
        .task(id: model.revision) {
            let new = RecordingStages.History(try? model.core?.recordingTimeline(recording: nil)).feedback
            if new != preview { attach = false; preview = new }
        }
    }
}
