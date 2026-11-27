import LocalAuthentication
import NurVoiceDesign
import NurVoiceKit
import SwiftUI
import UIKit

/// "einstellungen.": the desktop's numbered rail as a list. Each entry
/// pushes one page ("03 / 10", title, sections with setting rows).
struct SettingsView: View {
    @Environment(AppModel.self) private var model
    @AppStorage("rekorderModus") private var modus = RekorderModus.solo
    @State private var audioBytes: UInt64?

    var body: some View {
        @Bindable var model = model
        NavigationStack(path: $model.settingsPath) {
            ScrollView {
                VStack(alignment: .leading, spacing: 0) {
                    Linie(2, farbe: T.ink)
                    ForEach(Seite.allCases) { seite in
                        NavigationLink(value: EinstellungsZiel.seite(seite)) {
                            RailZeile(seite: seite) { wert(seite) }
                        }
                        .buttonStyle(.zeile)
                    }
                    Beschriftung("nurvoice \(Self.version) · iphone")
                        .padding(.top, 18)
                }
                .padding(.horizontal, T.Raum.rand)
                .padding(.top, 8)
                .padding(.bottom, 24)
            }
            .background(T.canvas)
            .navigationTitle("einstellungen.")
            .navigationDestination(for: EinstellungsZiel.self) { ziel in
                Group {
                    switch ziel {
                    case .seite(let s): s.ansicht
                    case .geraet(let device):
                        if let node = model.nodes.first(where: { $0.device == device }) { NodeDetail(node: node) }
                    case .konflikte: ConflictsView()
                    }
                }
                .environment(\.krumen, model.krumen(einstellungen: ziel))
            }
            .onAppear { audioBytes = (try? model.core?.storageOverview())?.audioBytes }
        }
    }

    static var version: String {
        Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String ?? "–"
    }

    @ViewBuilder
    private func wert(_ seite: Seite) -> some View {
        switch seite {
        case .geraete: RailWert(model.nodes.first(where: \.active)?.name ?? model.nodes.first?.name ?? "kein pc")
        case .aufnahme: RailWert(modus.titel)
        case .uebertragung: RailWert((model.core?.uploadRules().wifiOnly ?? false) ? "nur wlan" : "auch mobil")
        case .erkennung: RailWert(Sprache.name(model.settings.language))
        case .speicher: RailWert(audioBytes.map(Format.bytes) ?? "")
        case .schutz: RailWert(model.settings.appLock ? Schutz.wort : "aus")
        case .erlaubnisse:
            let n = model.erlaubnisse.fehlend
            if n > 0 {
                HStack(spacing: 7) {
                    Led(.signal)
                    Beschriftung("\(n) fehlt", farbe: T.signal)
                }
            } else {
                RailWert("alles da")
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
        case .geraete: "geräte"
        case .aufnahme: "aufnahme"
        case .uebertragung: "übertragung"
        case .erkennung: "erkennung"
        case .speicher: "speicher"
        case .schutz: "schutz"
        case .erlaubnisse: "erlaubnisse"
        case .erweitert: "erweitert"
        case .lizenzen: "lizenzen"
        case .rueckmeldung: "rückmeldung"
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
    /// A paired PC's page, by device id.
    case geraet(String)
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

/// A settings page: the breadcrumbs ("EINSTELLUNGEN / 03 ÜBERTRAGUNG",
/// the levels above tappable), the title with a period, then the
/// sections, on paper.
struct EinstellungsSeite<Inhalt: View>: View {
    let kopf: String
    let titel: String
    let inhalt: Inhalt
    @Environment(\.krumen) private var krumen

    init(_ seite: Seite, @ViewBuilder inhalt: () -> Inhalt) {
        self.kopf = "\(seite.nummer) \(seite.titel)"
        self.titel = seite.titel
        self.inhalt = inhalt()
    }

    /// `kopf`: the page's own last crumb (a PC's name, "konflikte").
    init(kopf: String, titel: String, @ViewBuilder inhalt: () -> Inhalt) {
        self.kopf = kopf
        self.titel = titel
        self.inhalt = inhalt()
    }

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 0) {
                Brotkrumen(krumen + [Krume(kopf)])
                Text("\(titel).")
                    .nvStil(.titel)
                    .foregroundStyle(T.ink)
                    .padding(.top, 8)
                    .accessibilityAddTraits(.isHeader)
                inhalt
            }
            .padding(.horizontal, T.Raum.rand)
            .padding(.bottom, 32)
            .frame(maxWidth: .infinity, alignment: .leading)
        }
        .background(T.paper)
        .navigationTitle(titel)
        .navigationBarTitleDisplayMode(.inline)
        .toolbar {
            // the title stands large in the page, not again in the bar
            ToolbarItem(placement: .principal) { Color.clear.frame(width: 1, height: 1) }
        }
        .toggleStyle(.schalter)
        .tint(T.signal)
    }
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
private struct Schalter: View {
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

/// "● gesichert" next to the setting that changed last, for a moment.
@MainActor
@Observable
final class Gesichert {
    private(set) var schluessel: String?
    @ObservationIgnored private var task: Task<Void, Never>?

    func melden(_ k: String) {
        schluessel = k
        AccessibilityNotification.Announcement("gesichert").post()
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
    /// A binding to one app setting that reports "gesichert" after a change.
    func einstellung<V>(_ kp: WritableKeyPath<AppSettings, V>, _ g: Gesichert, _ key: String) -> Binding<V> {
        Binding(get: { self.settings[keyPath: kp] }, set: { v in
            self.settings[keyPath: kp] = v
            g.melden(key)
        })
    }
}

enum Sprache {
    static let alle: [(wert: String, text: String)] = [("de", "deutsch"), ("en", "englisch")]

    static func name(_ code: String) -> String {
        alle.first { $0.wert == code }?.text ?? code
    }
}

enum Schutz {
    /// "face id", "touch id" or "code", whatever unlocks this phone.
    static var wort: String {
        let c = LAContext()
        _ = c.canEvaluatePolicy(.deviceOwnerAuthenticationWithBiometrics, error: nil)
        switch c.biometryType {
        case .faceID: return "face id"
        case .touchID: return "touch id"
        case .opticID: return "optic id"
        default: return "code"
        }
    }
}

// MARK: - 01 geräte

private struct GeraeteSeite: View {
    @Environment(AppModel.self) private var model

    var body: some View {
        EinstellungsSeite(.geraete) {
            SeitenAbschnitt("pcs", rechts: model.nodes.isEmpty ? nil : "\(model.nodes.count)")
            ForEach(model.nodes, id: \.device) { node in
                NavigationLink(value: EinstellungsZiel.geraet(node.device)) {
                    EZeile(node.name, hinweis: node.active ? "aktiv" : nil) {
                        Image(systemName: "chevron.right")
                            .font(.system(size: 13))
                            .foregroundStyle(T.faint)
                            .accessibilityHidden(true)
                    }
                }
                .buttonStyle(.zeile)
            }
            Taste("pc koppeln", art: model.nodes.isEmpty ? .primary : .normal, symbol: "qrcode") {
                model.showPairing = true
            }
            .padding(.top, 14)

            SeitenAbschnitt("mit dem pc")
            MitDemPC()

            SeitenAbschnitt("abgleich")
            EZeile("jetzt abgleichen", hinweis: letzterAbgleich, info: Erklaerung.abgleich) {
                if model.syncing {
                    Lauflicht()
                } else {
                    Button("abgleichen") { Task { await model.syncNow() } }
                        .buttonStyle(.textknopf)
                        .disabled(model.nodes.isEmpty)
                }
            }
            if let trouble = model.lastSync?.troubleText {
                Text(trouble)
                    .nvStil(.fein)
                    .foregroundStyle(T.signal)
                    .padding(.vertical, 8)
            }
            NavigationLink(value: EinstellungsZiel.konflikte) {
                EZeile("konflikte", info: Erklaerung.konflikte) {
                    HStack(spacing: 8) {
                        if model.conflicts.isEmpty {
                            Beschriftung("keine")
                        } else {
                            Zustand(.signal, "\(model.conflicts.count)", tinte: true)
                        }
                        Image(systemName: "chevron.right")
                            .font(.system(size: 13))
                            .foregroundStyle(T.faint)
                            .accessibilityHidden(true)
                    }
                }
            }
            .buttonStyle(.zeile)
        }
    }

    private var letzterAbgleich: String? {
        guard let s = model.lastSync else { return nil }
        return "zuletzt: \(s.receivedOps) empfangen · \(s.sentOps) gesendet · \(s.blobsUploaded) audio"
    }
}

/// A paired PC: what is known about it, make it the active one,
/// unpair it.
struct NodeDetail: View {
    @Environment(AppModel.self) private var model
    @Environment(\.dismiss) private var dismiss
    let node: PairedNode
    @State private var confirmUnpair = false

    var body: some View {
        EinstellungsSeite(kopf: node.active ? "\(node.name) · aktiv" : node.name, titel: node.name) {
            SeitenAbschnitt("pc")
            EZeile("gekoppelt") {
                Wert(Date(timeIntervalSince1970: Double(node.pairedMs) / 1000)
                    .formatted(.dateTime.day().month().year()))
            }
            ForEach(node.addrs, id: \.self) { a in
                EZeile("adresse") { Wert(a, mono: true) }
            }
            if let fp = node.tlsSha256 {
                EZeile("zertifikat", info: Erklaerung.zertifikat) { Wert(Fingerprint.short(fp), mono: true) }
            }
            if let id = node.irohId {
                EZeile("iroh", info: Erklaerung.iroh) { Wert(String(id.prefix(12)) + "…", mono: true) }
            }
            if node.bridge {
                EZeile("brücke", info: Erklaerung.bruecke) { Wert("ja") }
            }
            if let c = node.connectUrl {
                EZeile("connect") { Wert(c, mono: true) }
            }
            if node.active, let r = model.route {
                EZeile("weg") { Wert(r.wort) }
                ForEach(r.tried, id: \.self) { t in
                    let w = TriedWay(t)
                    EZeile(w.way.isEmpty ? "versucht" : w.way, hinweis: w.route) {
                        Zustand(.signal, w.reason.isEmpty ? "fehlgeschlagen" : w.reason)
                    }
                }
            }

            SeitenAbschnitt("aktionen")
            if !node.active {
                EZeile("als aktiven pc verwenden") {
                    Button("verwenden") {
                        model.perform { try $0.setActiveNode(device: node.device) }
                        Task { await model.connect() }
                    }
                    .buttonStyle(.textknopf)
                }
            }
            EZeile("entkoppeln") {
                Button("entkoppeln") { confirmUnpair = true }
                    .buttonStyle(.textknopf(.warnung))
            }
        }
        .confirmationDialog("\(node.name) entkoppeln?", isPresented: $confirmUnpair, titleVisibility: .visible) {
            Button("Entkoppeln", role: .destructive) {
                model.perform { try $0.unpair(device: node.device) }
                dismiss()
            }
        }
    }
}

/// A value on the right of a row, faint, selectable when it is an address.
private struct Wert: View {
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

// MARK: - 02 aufnahme

private struct AufnahmeSeite: View {
    @Environment(AppModel.self) private var model
    @AppStorage("rekorderModus") private var modus = RekorderModus.solo
    @AppStorage("scheibenBild") private var bild = ScheibenBild.spirale
    @State private var g = Gesichert()

    var body: some View {
        EinstellungsSeite(.aufnahme) {
            SeitenAbschnitt("rekorder")
            EZeile("modus", info: Erklaerung.modus, gesichert: g.ist("modus"), linie: false) { EmptyView() }
            Optionen("Modus", auswahl: Binding(get: { modus }, set: { modus = $0; g.melden("modus") }),
                     optionen: RekorderModus.allCases.map { ($0, $0.titel) })
                .padding(.bottom, 10)
                .overlay(alignment: .bottom) { Linie() }
            EZeile("einführung") {
                Taste("starten") {
                    model.einweisung = Einweisung()
                    model.tab = .record
                }
            }

            SeitenAbschnitt("scheibe")
            EZeile("bild", gesichert: g.ist("scheibe"), linie: false) { EmptyView() }
            Optionen("Bild der Scheibe", auswahl: Binding(get: { bild }, set: { bild = $0; g.melden("scheibe") }),
                     optionen: ScheibenBild.allCases.map { ($0, $0.titel) })
                .padding(.bottom, 10)
                .overlay(alignment: .bottom) { Linie() }

            SeitenAbschnitt("rückmeldung")
            EZeile("haptik", gesichert: g.ist("haptik")) {
                Schalter("Haptik", an: model.einstellung(\.haptics, g, "haptik"))
            }
        }
    }
}

// MARK: - 03 übertragung

private struct UebertragungSeite: View {
    @Environment(AppModel.self) private var model
    @State private var rules: UploadRules?
    @State private var g = Gesichert()

    /// The cellular limit's marks in bytes; 0 is "no limit".
    private static let grenzen: [(wert: UInt64, text: String)] =
        [(5, "5"), (10, "10"), (20, "20"), (50, "50"), (100, "100")].map { ($0.0 * 1_000_000, $0.1) } + [(0, "∞")]

    private static let tage: [(wert: UInt32, text: String)] =
        [(7, "7 tage"), (30, "30 tage"), (90, "90 tage"), (365, "1 jahr")]

    var body: some View {
        let r = rules ?? UploadRules(wifiOnly: false, cellularMaxBytes: 50_000_000, pauseInLowPower: true, syncAudio: true)
        EinstellungsSeite(.uebertragung) {
            SeitenAbschnitt("wann")
            EZeile("nur im wlan", info: Erklaerung.nurWlan, gesichert: g.ist("wlan")) {
                Schalter("Nur im WLAN", an: bind(r, \.wifiOnly, "wlan"))
            }
            VStack(alignment: .leading, spacing: 14) {
                EZeile("grenze für mobilfunk", info: Erklaerung.mobilfunkGrenze, gesichert: g.ist("grenze"),
                       linie: false) {
                    Anzeige(Self.grenzeText(Self.naechste(r.cellularMaxBytes)), .m,
                            farbe: r.wifiOnly ? T.faint : T.ink)
                }
                Regler("Grenze für Mobilfunk", auswahl: Binding(
                    get: { Self.naechste(r.cellularMaxBytes) },
                    set: { v in setze(r, \.cellularMaxBytes, v, "grenze") }
                ), stufen: Self.grenzen)
                .disabled(r.wifiOnly)
                .padding(.bottom, 14)
            }
            .overlay(alignment: .bottom) { Linie() }
            EZeile("im stromsparmodus pausieren", gesichert: g.ist("strom")) {
                Schalter("Im Stromsparmodus pausieren", an: bind(r, \.pauseInLowPower, "strom"))
            }

            SeitenAbschnitt("weg")
            EZeile("brücke", info: Erklaerung.bruecke, gesichert: g.ist("bruecke")) {
                BrueckenSchalter(g: g)
            }

            SeitenAbschnitt("audio")
            EZeile("audio an den pc", gesichert: g.ist("audio")) {
                Schalter("Audio an den PC", an: bind(r, \.syncAudio, "audio"))
            }
            VStack(alignment: .leading, spacing: 4) {
                EZeile("audio auf dem iphone behalten", gesichert: g.ist("tage"),
                       linie: false) {
                    EmptyView()
                }
                Optionen("Audio auf dem iPhone", auswahl: Binding(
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

// MARK: - 04 erkennung

private struct ErkennungSeite: View {
    @Environment(AppModel.self) private var model
    @State private var g = Gesichert()

    var body: some View {
        EinstellungsSeite(.erkennung) {
            SeitenAbschnitt("sprache")
            EZeile("sprache", gesichert: g.ist("sprache"), linie: false) { EmptyView() }
            Optionen("Sprache", auswahl: model.einstellung(\.language, g, "sprache"), optionen: Sprache.alle)
                .padding(.bottom, 8)
                .overlay(alignment: .bottom) { Linie() }

            SeitenAbschnitt("auf dem iphone")
            EZeile("vorab-transkript auf dem iphone", info: Erklaerung.vorab, gesichert: g.ist("vorab")) {
                Schalter("Vorab-Transkript", an: model.einstellung(\.previewTranscript, g, "vorab"))
            }
        }
    }
}

// MARK: - 06 schutz

private struct SchutzSeite: View {
    @Environment(AppModel.self) private var model
    @State private var g = Gesichert()

    var body: some View {
        EinstellungsSeite(.schutz) {
            SeitenAbschnitt("sperre")
            EZeile("mit \(Schutz.wort) sperren", gesichert: g.ist("sperre")) {
                Schalter("Mit \(Schutz.wort) sperren", an: model.einstellung(\.appLock, g, "sperre"))
            }
        }
    }
}

// MARK: - 07 erlaubnisse

private struct ErlaubnisseSeite: View {
    @Environment(AppModel.self) private var model

    var body: some View {
        let e = model.erlaubnisse
        EinstellungsSeite(.erlaubnisse) {
            SeitenAbschnitt("nötig")
            ForEach(Erlaubnisse.Art.allCases.filter(\.noetig)) { zeile($0, e) }
            SeitenAbschnitt("bei bedarf")
            ForEach(Erlaubnisse.Art.allCases.filter { !$0.noetig }) { zeile($0, e) }
            Taste("system-einstellungen", symbol: "arrow.up.forward.app") { Erlaubnisse.systemEinstellungen() }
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
                    Button(stand == .offen && art != .liveActivities ? "erlauben" : "ändern") {
                        Task { await e.anfragen(art) }
                    }
                    .buttonStyle(.textknopf)
                }
            }
        }
    }
}

// MARK: - 08 erweitert

private struct ErweitertSeite: View {
    @Environment(AppModel.self) private var model
    @State private var connectURL = ""
    @State private var relayURL = ""
    @State private var g = Gesichert()

    var body: some View {
        EinstellungsSeite(.erweitert) {
            SeitenAbschnitt("connect")
            Feld("adresse", platzhalter: "https://…", text: $connectURL, gesichert: g.ist("connect"),
                 info: Erklaerung.connect)
            EZeile("meldungen über connect", info: Erklaerung.meldungen, gesichert: g.ist("push")) {
                // on only with a server to send them: a switch that shows
                // "on" without one would promise what does not happen
                Schalter("Meldungen über Connect", an: Binding(
                    get: { model.pushAn },
                    set: { model.settings.pushViaConnect = $0; g.melden("push") }
                ))
                .disabled(model.settings.effectiveConnectURL == nil)
            }
            if model.pushAn {
                PushZeile()
            }
            EZeile("brücke", info: Erklaerung.bruecke, gesichert: g.ist("bruecke")) {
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
                Feld("relay-adresse", platzhalter: "https://…", text: $relayURL, gesichert: g.ist("relayurl"))
            }

            SeitenAbschnitt("dieses iphone")
            EZeile("geräte-id") {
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
        case .angemeldet: (.gruen, "angemeldet", nil)
        case .pcOffen: (.gelb, "pc nicht erreicht", nil)
        case .nichtAngemeldet(let grund): (.gelb, "nicht angemeldet", grund)
        case .abgelehnt(let grund): (.signal, "vom pc abgelehnt", grund)
        case .unbekannt:
            model.settings.pushHandle == nil ? (.aus, "nicht angemeldet", nil) : (.gelb, "pc nicht erreicht", nil)
        }
    }
}

/// The bridge switch (03 übertragung and 08 erweitert): on only while it
/// can carry anything, that is with a Connect server known.
private struct BrueckenSchalter: View {
    @Environment(AppModel.self) private var model
    let g: Gesichert

    var body: some View {
        Schalter("Brücke", an: Binding(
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
                if gesichert { Zustand(.gruen, "gesichert") }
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

// MARK: - 09 lizenzen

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
            EZeile("nurvoice") { Wert("GPL 3.0 oder neuer") }
            SeitenAbschnitt("bibliotheken")
            EZeile("rust-bibliotheken") { Wert("THIRD-PARTY-LICENSES.md", mono: true) }
            SeitenAbschnitt("schriften")
            ForEach(["Archivo (200, 250, 300, 350, 450)", "Archivo Wide (560)", "Doto (700)"], id: \.self) { f in
                EZeile(f) { Wert("OFL 1.1") }
            }
            Text(ofl)
                .font(.footnote.monospaced())
                .foregroundStyle(T.muted)
                .textSelection(.enabled)
                .padding(.top, 16)
        }
    }
}

// MARK: - 10 rückmeldung

private struct RueckmeldungSeite: View {
    @Environment(AppModel.self) private var model
    @State private var kopiert = false

    private var build: String {
        Bundle.main.object(forInfoDictionaryKey: "CFBundleVersion") as? String ?? "–"
    }

    private var infos: String {
        let id = model.core?.deviceId().prefix(8) ?? "–"
        return "NurVoice \(SettingsView.version) (\(build)) · iOS \(UIDevice.current.systemVersion) · \(id)"
    }

    var body: some View {
        EinstellungsSeite(.rueckmeldung) {
            SeitenAbschnitt("version")
            EZeile("nurvoice") { Wert("\(SettingsView.version) (\(build))") }
            EZeile("ios") { Wert(UIDevice.current.systemVersion) }
            EZeile("geräte-id") { Wert(String(model.core?.deviceId().prefix(8) ?? "–"), mono: true) }
            Taste(kopiert ? "kopiert" : "infos kopieren", led: kopiert ? Led(.gruen) : nil, breit: true,
                  quittiert: kopiert) {
                UIPasteboard.general.string = infos
                kopiert = true
            }
            .padding(.top, 18)
            .haptik(.erfolg, trigger: kopiert)
        }
    }
}
