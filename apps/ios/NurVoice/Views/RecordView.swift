import NurVoiceDesign
import NurVoiceKit
import SwiftUI
import UIKit

/// The "Record" tab: the modem while no PC is paired (and the user did
/// not choose to record without one), else the field recorder. After a
/// pairing the modem's display turns into the recorder's.
struct RecordView: View {
    @Environment(AppModel.self) private var model
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @AppStorage("erststartUebersprungen") private var erststartUebersprungen = false
    @Namespace private var geraet
    @State private var modem = true
    @State private var linkOK = false

    private var brauchtModem: Bool {
        model.nodes.isEmpty && !model.archiveUnavailable && !erststartUebersprungen
    }

    private var sheetOffen: Bool {
        model.showPairing || model.pendingPairingCode != nil
    }

    var body: some View {
        NavigationStack {
            Group {
                if modem {
                    ModemFront(geraet: geraet, linkOK: linkOK, nurAufnehmen: { erststartUebersprungen = true }) {
                        // the first tap is the consent; the first screen is done with it
                        erststartUebersprungen = true
                        Task { await model.setCloud(true) }
                    }
                    .frame(maxWidth: 560)
                    .frame(maxWidth: .infinity)
                    .transition(.opacity)
                } else {
                    Rekorder(geraet: geraet)
                        .transition(.asymmetric(insertion: .opacity, removal: .opacity))
                }
            }
            .toolbar(.hidden, for: .navigationBar)
            .background(T.canvas)
        }
        .onAppear { modem = brauchtModem }
        .onChange(of: brauchtModem) { _, neu in
            if neu { modem = true } else { Task { await uebergang() } }
        }
        .onChange(of: sheetOffen) { _, offen in
            if !offen, modem, !brauchtModem { Task { await uebergang() } }
        }
    }

    /// The modem says LINK OK, then becomes the recorder; the tour follows
    /// the first time.
    private func uebergang() async {
        guard modem, !sheetOffen, !brauchtModem else { return }
        if !model.nodes.isEmpty {
            linkOK = true
            try? await Task.sleep(for: .seconds(reduceMotion ? 0.3 : 1.1))
        }
        withAnimation(reduceMotion ? nil : .spring(response: 0.6, dampingFraction: 0.82)) {
            modem = false
        }
        linkOK = false
    }
}

/// Recording time as "04:31" (or "1:04:31"), the clock's format.
func uhr(ms: UInt64) -> String {
    let s = Int(ms / 1000)
    let h = s / 3600, m = (s % 3600) / 60, sek = s % 60
    return h > 0 ? String(format: "%d:%02d:%02d", h, m, sek) : String(format: "%02d:%02d", m, sek)
}

/// How the record key tells a tap from a hold.
enum RekorderGeste {
    /// Up within this many seconds: a tap (latch); longer: a hold (snippet).
    static let tippGrenze: TimeInterval = 0.3
    /// Degrees per second of the spinning disc: one turn in fifteen seconds,
    /// the pace the player turns at, so the sound on the platter keeps step.
    static let drehzahl: Double = 24
}

// MARK: - the field recorder

/// The field recorder: the dark display at the top (time, PC and its way,
/// in conversation mode the lanes; at its foot always the four stages of the
/// recording as lit cut-outs), the function keys SOLO |
/// GESPRÄCH, and the disc with the record key in the lower half.
///
/// Solo: hold the key = snippet (the disc spins while held, the recording
/// ends on release); tap = the long note latches (orange ring, the disc
/// keeps spinning) until the next tap. A recording starts on touch-down,
/// as a snippet, so nothing of the first word is lost; a quick release
/// turns it into a long note. Conversation: tap to latch, tap to stop.
struct Rekorder: View {
    let geraet: Namespace.ID
    @Environment(AppModel.self) private var model
    @Environment(RecordingController.self) private var recorder
    @Environment(PegelSammler.self) private var pegel
    @Environment(\.haptikAn) private var haptikAn
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @Environment(\.dynamicTypeSize) private var typeSize
    @AppStorage("rekorderModus") private var modus = RekorderModus.solo
    @AppStorage(Spuren.pcSchluessel) private var pcSpur = ""
    @AppStorage(Einweisung.fertigSchluessel) private var einweisungFertig = false

    @State private var gedrueckt = false
    @State private var druckSeit = Date()
    @State private var aktion = Aktion.nichts
    @State private var startLaeuft = false
    @State private var losNach: TimeInterval?
    @State private var schwung = Schwung()
    @State private var fehler: String?
    @State private var mikroWahl = false
    @State private var umdrehungen = 0
    @State private var stadien = RecordingStages(journal: nil, hasRecording: false, previewRunning: false,
                                                 previewFinished: false, tracks: [])
    /// The platter's angle when the running recording started.
    @State private var startWinkel: Double = 0

    enum Aktion { case nichts, halten, stoppen, gespraech, uebung }

    /// The display keeps one height in every state, so nothing jumps: its
    /// face above and the row of stages at its foot, which stays in place.
    private static let displayHoehe = T.displayHoehe

    var body: some View {
        Group {
            if typeSize.isAccessibilitySize {
                ScrollView { inhalt(scheibe: 280) }
            } else {
                GeometryReader { g in
                    // display, keys, legend and gaps; the disc takes the rest
                    let rest = g.size.height - Self.displayHoehe - 44 - 3 - 30 - 12 * 3 - 12
                    let breite = min(g.size.width, 560)
                    inhalt(scheibe: max(180, min(breite - 2 * T.Raum.rand, rest)))
                        .frame(width: breite)
                        .frame(width: g.size.width, height: g.size.height, alignment: .top)
                }
            }
        }
        #if DEBUG
        .overlay(alignment: .topTrailing) {
            if SampleData.active == .stadiumAblauf { FilmFlimmern() }
        }
        #endif
        .onAppear { erscheint(); aktualisiereStadien() }
        .onChange(of: model.queue) { _, _ in aktualisiereStadien() }
        .onChange(of: model.revision) { _, _ in aktualisiereStadien() }
        .onChange(of: recorder.journal?.state) { _, _ in aktualisiereStadien() }
        .onChange(of: recorder.zuletzt) { _, _ in aktualisiereStadien() }
        .onChange(of: recorder.laufendeVorschauen) { _, _ in aktualisiereStadien() }
        .onChange(of: recorder.fehlgeschlageneVorschauen) { _, _ in aktualisiereStadien() }
        .onChange(of: recorder.vorschauStand) { _, _ in aktualisiereStadien() }
        .onChange(of: recorder.writeError) { _, _ in aktualisiereStadien() }
        .onChange(of: model.einweisung != nil) { _, _ in aktualisiereStadien() }
        .onChange(of: recorder.isRecording) { _, laeuft in
            if laeuft { startWinkel = schwung.winkel(.now) }
            aktualisiereStadien()
            drehe(laeuft && !recorder.isInterrupted)
        }
        .onChange(of: recorder.isInterrupted) { _, unterbrochen in drehe(recorder.isRecording && !unterbrochen) }
        .onChange(of: modus) { _, m in model.einweisung?.modus(m) }
        .sheet(isPresented: $mikroWahl) { MikroWahl() }
        // the introduction's last step; swiping it away skips it
        .sheet(isPresented: Binding(get: { model.einweisung?.schritt == .datenschutz },
                                    set: { if !$0 { model.einweisung?.beenden() } })) {
            if let e = model.einweisung { EinfuehrungDatenschutz(e: e) }
        }
    }

    private func inhalt(scheibe d: CGFloat) -> some View {
        VStack(spacing: 12) {
            Display {
                VStack(spacing: T.Stadien.abstand) {
                    // a device display: its type grows to the largest standard size,
                    // beyond that VoiceOver and the collection carry the text
                    ZStack(alignment: .topLeading) {
                        anzeige
                            .id(anzeigeArt)
                            .transition(reduceMotion ? .opacity
                                : .asymmetric(insertion: .opacity.combined(with: .offset(y: 10)), removal: .opacity))
                    }
                    .dynamicTypeSize(...DynamicTypeSize.xxxLarge)
                    .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
                    // whatever the face holds, it never reaches into the stages
                    // (sideways the mask is wider, so an LED's halo stays whole)
                    .mask { Rectangle().padding(.horizontal, -T.Raum.x2) }
                    StadienLeiste(mikro: stadium(stadien.microphone), handy: stadium(stadien.phone),
                                  wolke: stadium(stadien.cloud), pc: stadium(stadien.pc),
                                  wolkeTipp: model.einweisung == nil ? { model.openSettings(.geraete) } : nil,
                                  pcTipp: model.einweisung == nil ? { model.openSettings(.geraete) } : nil,
                                  tippHinweis: String(localized: "opens the devices"))
                }
            }
            .frame(minHeight: Self.displayHoehe, maxHeight: typeSize.isAccessibilitySize ? nil : Self.displayHoehe)
            .animation(reduceMotion ? .easeInOut(duration: 0.2) : .spring(response: 0.42, dampingFraction: 0.86),
                       value: anzeigeArt)
                .matchedGeometryEffect(id: "display", in: geraet)
            tastenreihe
            scheibenfeld(d)
            legende
        }
        .padding(.horizontal, T.Raum.rand)
        .padding(.top, 8)
        .padding(.bottom, 12)
    }

    private func aktualisiereStadien() {
        stadien = berechneStadien()
    }

    private func berechneStadien() -> RecordingStages {
        #if DEBUG
        if let stufe = SampleData.active?.stufe {
            return RecordingStages(journal: stufe.journal, hasRecording: true,
                                   previewRunning: stufe.previewRunning, previewFinished: stufe.previewFinished,
                                   tracks: stufe.track.map { [$0] } ?? [])
        }
        #endif
        let id = ergebnis?.recording
        let items = model.queue.filter { $0.recording == id }
        let tracks = items.map { item in
            RecordingStageTrack(trackID: item.track, attemptID: item.id, stage: item.stage.key, size: item.size,
                                sent: model.hochgeladen[item.id].map { _ in item.sent },
                                pcConfirmed: item.nodeConfirmed,
                                mailboxDelivered: item.via == .bridge && item.stage == .waiting,
                                failureOrigin: item.failureOrigin.map { $0 == .nodeJob ? .nodeJob : .transport })
        }
        let detail = id.flatMap { model.detail($0) }
        let preview = detail?.transcript
        return RecordingStages(journal: recorder.journal?.state, hasRecording: recorder.isRecording || ergebnis != nil,
                               previewRunning: id.map { recorder.laufendeVorschauen.contains($0) } ?? false,
                               previewFinished: preview?.preview == true, tracks: tracks,
                               expectedTracks: detail.map { Set($0.tracks.map(\.id)) } ?? (id == nil ? nil : []),
                               recordingError: recorder.writeError != nil,
                               previewError: id.map { recorder.fehlgeschlageneVorschauen.contains($0) } ?? false)
    }

    private func stadium(_ licht: RecordingStageLight) -> Stadium {
        switch licht {
        case .off: .aus
        case .active: .aktiv
        case .progress(let p): .fortschritt(p)
        case .done: .fertig
        case .error: .fehler
        }
    }

    // MARK: display

    private var ergebnis: RecordingController.Abgeschlossen? {
        recorder.isRecording || model.einweisung != nil ? nil : recorder.zuletzt
    }

    /// Which face the display shows; a change morphs it.
    private var anzeigeArt: String {
        if model.einweisung != nil { return "einweisung" }
        if ergebnis != nil { return "ergebnis" }
        return modus == .gespraech || recorder.journal?.kind == .meeting ? "gespraech" : "solo"
    }

    @ViewBuilder
    private var anzeige: some View {
        if let e = model.einweisung {
            EinweisungAnzeige(e: e)
        } else if let z = ergebnis {
            ErgebnisAnzeige(z: z, fehlerText: fehler) { fehler = $0 }
        } else if modus == .gespraech || recorder.journal?.kind == .meeting {
            GespraechAnzeige(pcSpur: $pcSpur, mikroWahl: $mikroWahl, fehler: fehler)
        } else {
            SoloAnzeige(gehalten: gedrueckt && aktion == .halten, fehler: fehler)
        }
    }

    // MARK: keys under the display

    @ViewBuilder
    private var tastenreihe: some View {
        if let z = ergebnis {
            ZwischenablageTaste(z: z) { fehler = $0 }
        } else {
            ModusTasten(String(localized: "Mode"), auswahl: $modus, optionen: RekorderModus.allCases.map { ($0, $0.titel) },
                        gesperrt: recorder.isRecording || startLaeuft)
        }
    }

    // MARK: the disc

    private var rast: Bool {
        if let e = model.einweisung { return e.rast }
        return recorder.isRecording && (recorder.journal?.kind != .memo || !gedrueckt)
    }

    private var mitte: Drehscheibe.Mitte {
        if model.einweisung?.rast == true { return .stopp }
        if recorder.isInterrupted { return .fortsetzen }
        return rast ? .stopp : .aufnahme
    }

    @ViewBuilder
    private func scheibenfeld(_ d: CGFloat) -> some View {
        ZStack {
            if let e = model.einweisung, e.schritt == .rad {
                JogRad(laeuft: false, beschriftung: String(localized: "Wheel for practice")) { n, _ in
                    e.gedreht(n)
                    return .tick
                } tippen: {}
                .frame(width: d, height: d)
            } else {
                TimelineView(.animation(paused: reduceMotion || schwung.ruht(.now))) { ctx in
                    Drehscheibe(winkel: reduceMotion ? 0 : schwung.winkel(ctx.date), gedrueckt: gedrueckt,
                                rast: rast, mitte: mitte, aktiv: !recorder.isFinishing || recorder.isRecording,
                                marken: reduceMotion ? [] : markenWinkel, spur: spur,
                                // a failed upload leaves the wreath dark: only the red cloud speaks
                                uploadFortschritt: stadien.cloud == .error ? nil : stadien.uploadProgress,
                                uploadLaeuft: stadien.uploadIndeterminate && stadien.cloud != .error,
                                kranz: true)
                        .onChange(of: Int(schwung.winkel(ctx.date) / 360)) { _, n in umdrehung(n) }
                }
                .frame(width: d, height: d)
                .contentShape(Circle())
                .gesture(
                    DragGesture(minimumDistance: 0)
                        .onChanged { _ in druck() }
                        .onEnded { _ in los() }
                )
                .accessibilityElement()
                .accessibilityLabel("Record key")
                .accessibilityValue(zustandWort)
                .accessibilityHint(recorder.isRecording ? "" : modus == .solo
                    ? String(localized: "Double-tap records a long note. For a snippet, choose the action Snippet.")
                    : String(localized: "Double-tap starts the conversation."))
                .accessibilityAddTraits(.isButton)
                .accessibilityAction { voiceOverTippen() }
                .accessibilityAction(named: "Snippet") { voiceOverSchnipsel() }
            }
        }
        .frame(maxWidth: .infinity)
        .frame(height: d)
        .overlay(alignment: .bottomLeading) {
            if markeMoeglich {
                MarkenTaste()
                    .transition(.opacity.combined(with: .offset(y: 6)))
            }
        }
        .animation(T.kurve(T.dauer), value: markeMoeglich)
    }

    /// MARKER is there while a recording is latched (a held snippet ends
    /// on release, a mark would be lost in it).
    private var markeMoeglich: Bool {
        recorder.isRecording && model.einweisung == nil && !(gedrueckt && aktion == .halten)
            && recorder.journal?.kind != .memo
    }

    /// The marks as notches on the platter: where the index mark stood
    /// under the pointer when each was set, so they turn away with it.
    private var markenWinkel: [Double] {
        (recorder.journal?.markers ?? []).map { -(startWinkel + Double($0.atMs) / 1000 * RekorderGeste.drehzahl) }
    }

    /// What the platter draws. Recording: the level collected so far (ten
    /// values a second, the newest ending now) and its marks. After the stop:
    /// the track of that recording, standing, for as long as its result is
    /// shown; a new recording, closing the result or its recording going away
    /// empties it.
    private var spur: Tonspur {
        if recorder.isRecording, model.einweisung == nil {
            let jetzt = Double(recorder.recordedMs()) / 1000
            // the values of the recording before are not this one's, until the collection begins
            let werte = pegel.herkunft == recorder.journal?.id ? pegel.werte : []
            return Tonspur(art: .recorder, jetzt: jetzt, dauer: jetzt, werte: werte, rate: 10,
                           start: jetzt - Double(werte.count) / 10,
                           marken: (recorder.journal?.markers ?? []).map { Double($0.atMs) / 1000 })
        }
        guard let z = ergebnis, pegel.herkunft == z.journal, !pegel.laeuft, !pegel.werte.isEmpty else {
            return Tonspur(art: .recorder, jetzt: 0, dauer: 0, werte: [], rate: 10)
        }
        let ende = Double(pegel.laengeMs) / 1000
        return Tonspur(art: .recorder, jetzt: ende, dauer: ende, werte: pegel.werte, rate: 10,
                       start: ende - Double(pegel.werte.count) / 10, marken: pegel.marken)
    }

    /// The printed labels under the disc, like on the casing.
    private var legende: some View {
        HStack(spacing: 18) {
            if model.einweisung != nil {
                EmptyView()
            } else if recorder.isInterrupted {
                Zustand(.gelb, String(localized: "interrupted"), tinte: true)
                Beschriftung(String(localized: "tap = resume"))
            } else if recorder.isRecording && gedrueckt && aktion == .halten {
                Zustand(.signal, String(localized: "hold"), verhalten: .atmet, tinte: true)
            } else if recorder.isRecording {
                Zustand(.signal, String(localized: "latch"), verhalten: .atmet, tinte: true)
                Beschriftung(String(localized: "tap = stop"))
            } else if modus == .gespraech {
                Beschriftung(String(localized: "tap"), farbe: T.ink)
            } else {
                Beschriftung(String(localized: "hold"), farbe: T.ink)
                Beschriftung(String(localized: "tap = latch"))
            }
        }
        .frame(height: 30)
        .accessibilityHidden(true)
    }

    private var zustandWort: String {
        if recorder.isInterrupted { return String(localized: "interrupted") }
        if recorder.isRecording {
            let art = recorder.journal?.kind.title ?? ""
            return String(localized: "\(art) running, \(Anzeige.gesprochen(sekunden: Int(recorder.recordedMs() / 1000)))")
        }
        return String(localized: "ready, \(modus.titel)")
    }

    // MARK: gestures

    private func spiele(_ h: Haptik) {
        HaptikGeber.shared.spiele(h, an: haptikAn)
    }

    private func druck() {
        guard !gedrueckt else { return }
        HaptikGeber.shared.vorbereiten()
        gedrueckt = true
        druckSeit = .now
        spiele(.scheibeDruck)
        if let e = model.einweisung {
            aktion = .uebung
            if e.schritt == .halten { drehe(true) }
            return
        }
        fehler = nil
        if recorder.isRecording {
            aktion = .stoppen
        } else if recorder.isFinishing && recorder.journal != nil || startLaeuft {
            aktion = .nichts
        } else if modus == .gespraech {
            aktion = .gespraech
        } else {
            aktion = .halten
            recorder.vergiss()
            starte(.memo)
        }
    }

    private func los() {
        guard gedrueckt else { return }
        gedrueckt = false
        let dauer = Date().timeIntervalSince(druckSeit)
        switch aktion {
        case .uebung:
            guard let e = model.einweisung else { return }
            if let h = e.losgelassen(nach: dauer) { spiele(h) } else { spiele(.loslassen) }
            drehe(e.rast)
        case .stoppen:
            if recorder.isInterrupted {
                recorder.resume()
                spiele(.rast)
            } else {
                stoppe()
            }
        case .gespraech:
            recorder.vergiss()
            starte(.meeting)
        case .halten:
            if startLaeuft { losNach = dauer } else { entscheide(dauer) }
        case .nichts:
            spiele(.loslassen)
        }
        aktion = .nichts
    }

    /// The finger came up after `dauer`: a tap latches the long note, a
    /// hold ends the snippet.
    private func entscheide(_ dauer: TimeInterval) {
        guard recorder.isRecording else { return }
        if dauer < RekorderGeste.tippGrenze {
            recorder.wechsleArt(.note)
            spiele(.rast)
        } else {
            spiele(.loslassen)
            Task { try? await recorder.stop() }
        }
    }

    private func starte(_ kind: RecordingKindKey) {
        startLaeuft = true
        losNach = nil
        let origin = kind == .meeting && !pcSpur.isEmpty ? SecondMic.origin : "app"
        Task {
            defer {
                startLaeuft = false
                losNach = nil
            }
            do {
                try await recorder.start(kind: kind, origin: origin)
                spiele(kind == .meeting ? .rast : .aufnahmeStart)
                if kind == .memo, let d = losNach { entscheide(d) }
            } catch {
                fehler = userMessage(error)
                spiele(.fehler)
            }
        }
    }

    private func stoppe() {
        spiele(.aufnahmeStopp)
        Task { try? await recorder.stop() }
    }

    private func voiceOverTippen() {
        if recorder.isRecording {
            recorder.isInterrupted ? recorder.resume() : stoppe()
            return
        }
        recorder.vergiss()
        if modus == .gespraech {
            starte(.meeting)
        } else {
            // started as a snippet and latched at once: a long note
            losNach = 0
            starte(.memo)
        }
    }

    private func voiceOverSchnipsel() {
        guard !recorder.isRecording, modus == .solo else { return }
        recorder.vergiss()
        // stays a snippet: the next activation stops it
        starte(.memo)
    }

    // MARK: spin

    private func erscheint() {
        #if DEBUG
        if let s = SampleData.active {
            if s.gespraech { modus = .gespraech; pcSpur = SampleData.node.device }
            if [.start, .tasteGedrueckt, .gehalten, .aufnahme, .ergebnis, .vorab, .pcfertig, .datenschutz, .soloFehler,
                .stadiumVorschau, .stadiumUpload, .stadiumPC, .stadiumFertig, .stadiumFehler, .stadiumAblauf].contains(s) {
                modus = .solo
            }
            if s == .gehalten { gedrueckt = true; aktion = .halten }
            if s == .tasteGedrueckt { gedrueckt = true }
            if s == .soloFehler || s == .gespraechFehler {
                fehler = "Das Mikrofon ist gerade nicht verfügbar. Ein anderes Programm nutzt es, beende es und versuche es noch einmal."
            }
        }
        #endif
        if recorder.isRecording && !recorder.isInterrupted {
            // a running recording: the disc stands where its time puts it
            startWinkel = 0
            schwung = Schwung(winkel: Double(recorder.recordedMs()) / 1000 * RekorderGeste.drehzahl)
            schwung.setze(ziel: RekorderGeste.drehzahl, tau: 0.01)
        }
        #if DEBUG
        if SampleData.active != nil && SampleData.active != .einweisung { return }
        #endif
        if !einweisungFertig, model.einweisung == nil {
            model.einweisung = Einweisung()
        }
        model.einweisung?.modusStart = modus
    }

    /// Spins the disc up (a recording runs) or lets it coast out.
    private func drehe(_ an: Bool) {
        schwung.setze(ziel: an ? RekorderGeste.drehzahl : 0, tau: an ? 0.35 : 0.8)
    }

    /// One turn passed: a faint tick while a finger holds the disc.
    private func umdrehung(_ n: Int) {
        guard n != umdrehungen else { return }
        umdrehungen = n
        if gedrueckt { spiele(.umdrehung) }
    }
}

// MARK: - display faces

/// The display's top line: the active PC and its way. Opens "stand.".
private struct PCKopf: View {
    @Environment(AppModel.self) private var model

    var body: some View {
        Button {
            model.showStand()
        } label: {
            DisplayKopf(led: model.routeLed, links: model.routeName,
                        rechts: model.nodes.isEmpty && !model.cloudIstWeg ? String(localized: "iphone only") : model.routeWort)
                .frame(minHeight: 30)
                .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityHint("Shows what is on its way to the PC.")
    }
}

/// Solo: the time in Doto, the state with its LED, marks and a failure's
/// text. The level is not drawn here: the disc has it.
private struct SoloAnzeige: View {
    @Environment(RecordingController.self) private var recorder
    let gehalten: Bool
    let fehler: String?

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            PCKopf()
            HStack(alignment: .center) {
                Group {
                    if recorder.isRecording {
                        TimelineView(.periodic(from: .now, by: 0.25)) { _ in zeit(recorder.recordedMs(), an: true) }
                    } else {
                        zeit(0, an: false)
                    }
                }
                Spacer(minLength: 0)
                if recorder.isRecording {
                    Led(recorder.writeError == nil ? .gruen : .signal,
                        wort: recorder.writeError == nil ? String(localized: "saved on the iPhone") : String(localized: "not saved"))
                }
            }
            .frame(height: meldung == nil ? 82 : 48)
            HStack(spacing: 12) {
                zustand
                Spacer(minLength: 8)
                if let n = recorder.journal?.markers.count, n > 0 {
                    HStack(spacing: 6) {
                        Rectangle().fill(T.signal).frame(width: 6, height: 6)
                        Anzeige("\(n)", .s, farbe: T.muted)
                    }
                    .accessibilityElement(children: .ignore)
                    .accessibilityLabel(n == 1 ? String(localized: "1 marker") : String(localized: "\(n) markers"))
                }
            }
            .frame(minHeight: 22)
            Spacer(minLength: 6)
            if let f = meldung {
                // takes what is left and is cut off there; VoiceOver reads all of it
                Text(f)
                    .nvStil(.fein)
                    .foregroundStyle(T.signal)
                    .lineLimit(3)
                    .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
            }
        }
    }

    /// A failure's text; the time shrinks to make room for it.
    private var meldung: String? { fehler ?? recorder.writeError ?? recorder.lastError }

    private func zeit(_ ms: UInt64, an: Bool) -> some View {
        let groesse: CGFloat = meldung == nil ? 72 : 40
        return DotoText(uhr(ms: ms), font: .custom(Schrift.doto, size: groesse, relativeTo: .largeTitle),
                        farbe: an ? T.ink : T.faint, schein: groesse * 0.07,
                        geistStaerke: an ? 1 : 0.4)
            .lineLimit(1)
            .minimumScaleFactor(0.5)
            .dynamicTypeSize(...DynamicTypeSize.xxxLarge)
            .accessibilityLabel(Anzeige.gesprochen(sekunden: Int(ms / 1000)))
    }

    @ViewBuilder
    private var zustand: some View {
        if recorder.isInterrupted {
            Zustand(.gelb, String(localized: "interrupted"), tinte: true)
        } else if recorder.isRecording, recorder.journal?.kind == .memo, gehalten {
            Zustand(.signal, String(localized: "hold · snippet"), verhalten: .atmet, tinte: true)
        } else if recorder.isRecording {
            Zustand(.signal, String(localized: "latch · note"), verhalten: .atmet, tinte: true)
        } else if recorder.isFinishing {
            HStack(spacing: 8) {
                Lauflicht()
                Beschriftung(String(localized: "saving"), farbe: T.ink)
            }
        } else {
            Zustand(.aus, String(localized: "ready"))
        }
    }
}

/// Conversation: the lanes of a multitrack recorder. Lane 1 is this
/// iPhone; "+ MIC" adds a PC as microphone 2 (the existing second
/// microphone). Every lane has its name (tap to rename) and an LED:
/// green ready, orange recording.
private struct GespraechAnzeige: View {
    @Environment(AppModel.self) private var model
    @Environment(RecordingController.self) private var recorder
    @Environment(PegelSammler.self) private var pegel
    @Environment(\.haptikAn) private var haptikAn
    @Environment(\.dynamicTypeSize) private var typeSize
    @Binding var pcSpur: String
    @Binding var mikroWahl: Bool
    let fehler: String?
    /// A lane's height: lower from the larger text sizes on, so both lanes
    /// and the line above them keep fitting in the display.
    private var spurHoehe: CGFloat { typeSize >= .xLarge ? 32 : 40 }
    @State private var umbenennen: String?
    @State private var name = ""
    @State private var namen = Spuren.namen()

    private var pc: PairedNode? {
        model.nodes.first { $0.device == pcSpur }
    }

    /// The PCs that would transcribe, when none can tell voices apart (the
    /// speaker model is missing): the active one, or those a router reaches.
    /// nil when one can, or nobody answered yet.
    private var ohneSprechertrennung: String? {
        guard !recorder.isRecording, let r = model.route, !r.speakers else { return nil }
        if r.roles.contains(.compute) { return r.nodeName }
        let pcs = r.hosts.filter { $0.reachable && $0.roles.contains(.compute) }.map(\.name)
        return pcs.isEmpty ? nil : pcs.joined(separator: ", ")
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            PCKopf()
            HStack {
                Group {
                    if recorder.isRecording {
                        TimelineView(.periodic(from: .now, by: 0.25)) { _ in zeit(recorder.recordedMs(), an: true) }
                    } else {
                        zeit(0, an: false)
                    }
                }
                Spacer(minLength: 8)
                if let n = recorder.journal?.markers.count, n > 0 {
                    HStack(spacing: 6) {
                        Rectangle().fill(T.signal).frame(width: 6, height: 6)
                        Anzeige("\(n)", .s, farbe: T.muted)
                    }
                    .accessibilityElement(children: .ignore)
                    .accessibilityLabel(n == 1 ? String(localized: "1 marker") : String(localized: "\(n) markers"))
                    .padding(.trailing, 6)
                }
                if recorder.isInterrupted {
                    Zustand(.gelb, String(localized: "interrupted"), tinte: true)
                } else if recorder.isRecording {
                    Zustand(.signal, String(localized: "conversation"), verhalten: .atmet, tinte: true)
                } else {
                    Zustand(.aus, String(localized: "ready"))
                }
            }
            .frame(height: 44)
            if let fehler {
                Text(fehler).nvStil(.fein).foregroundStyle(T.signal).lineLimit(1)
            } else if let pc = ohneSprechertrennung {
                // the transcript would be one block: the voices need the model on the PC
                Zustand(.gelb, String(localized: "speaker separation missing on \(pc.lowercased())"))
                    .lineLimit(1)
                    .padding(.bottom, 4)
            }
            VStack(spacing: 0) {
            spur(1, Spuren.iphone, "iphone", led: recorder.isRecording ? .signal : .gruen) {
                Pegelspur(werte: recorder.isRecording ? pegel.werte : [], hoehe: 16, mitRahmen: false,
                          breite: 2, abstand: 1)
            }
            if let pc {
                spur(2, pc.device, pc.name, led: recorder.isRecording ? .signal : model.mikroZustand(pc).led) {
                    strichel
                }
                .contextMenu {
                    if !recorder.isRecording {
                        Button("Remove", role: .destructive) { pcSpur = "" }
                    }
                }
                .accessibilityAction(named: "Remove") { if !recorder.isRecording { pcSpur = "" } }
            } else {
                Button {
                    mikroWahl = true
                } label: {
                    HStack(spacing: 8) {
                        HStack(spacing: 8) {
                            Image(systemName: "plus").font(.system(size: 11, weight: .bold))
                            Beschriftung(String(localized: "mic"), farbe: T.ink)
                        }
                        .frame(width: Self.spalte + 16, alignment: .leading)
                        strichel
                    }
                    .frame(height: spurHoehe)
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .disabled(recorder.isRecording)
                .accessibilityLabel("Add microphone")
            }
            }
            .overlay {
                // a mark is one point in time across every lane
                if let j = recorder.journal, !j.markers.isEmpty {
                    TimelineView(.periodic(from: .now, by: 0.25)) { _ in
                        MarkenTicks(marken: j.markers.map(\.atMs), jetztMs: nowMs() - j.startedMs, schritt: 3)
                    }
                    .padding(.leading, Self.spalte + 16)
                }
            }
            Spacer(minLength: 0)
        }
        .onChange(of: pcSpur) { alt, neu in
            if alt.isEmpty, !neu.isEmpty { HaptikGeber.shared.spiele(.spur, an: haptikAn) }
        }
        .alert("Track name", isPresented: Binding(get: { umbenennen != nil }, set: { if !$0 { umbenennen = nil } })) {
            TextField("Name", text: $name)
            Button("Set") {
                if let s = umbenennen {
                    Spuren.setze(name, fuer: s)
                    namen = Spuren.namen()
                }
            }
            Button("Cancel", role: .cancel) {}
        }
    }

    /// Width of the lane names, so every lane's track starts at one x.
    static let spalte: CGFloat = 150

    private var strichel: some View {
        Line()
            .stroke(T.rule, style: StrokeStyle(lineWidth: 1, dash: [3, 3]))
            .frame(height: 1)
            .frame(maxWidth: .infinity)
    }

    private func zeit(_ ms: UInt64, an: Bool) -> some View {
        DotoText(uhr(ms: ms), font: .custom(Schrift.doto, size: 34, relativeTo: .title),
                 farbe: an ? T.ink : T.faint, schein: 2.5, geistStaerke: an ? 1 : 0.4)
            .lineLimit(1)
            .dynamicTypeSize(...DynamicTypeSize.xxxLarge)
            .accessibilityLabel(Anzeige.gesprochen(sekunden: Int(ms / 1000)))
    }

    private func spur<Spurbild: View>(_ nummer: Int, _ id: String, _ geraet: String, led: Led.Farbe,
                                      @ViewBuilder bild: () -> Spurbild) -> some View {
        let eigen = namen[id]
        return HStack(spacing: 8) {
            Led(led, recorder.isRecording ? .atmet : .steht)
            Button {
                name = eigen ?? ""
                umbenennen = id
            } label: {
                HStack(spacing: 6) {
                    Beschriftung("\(nummer) \(geraet)", farbe: T.ink)
                    if let eigen { Beschriftung("· \(eigen)") }
                }
                .lineLimit(1)
                .frame(width: Self.spalte, height: spurHoehe, alignment: .leading)
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            bild()
        }
        .frame(height: spurHoehe)
        .overlay(alignment: .bottom) { Rectangle().fill(T.rule).frame(height: 1) }
        .accessibilityElement(children: .combine)
        .accessibilityLabel("Track \(nummer), \(geraet)\(eigen.map { ", \($0)" } ?? "")")
        .accessibilityValue(led == .gruen ? String(localized: "ready")
            : led == .signal ? String(localized: "recording now") : String(localized: "not connected"))
        .accessibilityAction(named: "Rename") {
            name = eigen ?? ""
            umbenennen = id
        }
    }
}

/// A horizontal line for dashed lanes.
private struct Line: Shape {
    func path(in rect: CGRect) -> Path {
        var p = Path()
        p.move(to: CGPoint(x: rect.minX, y: rect.midY))
        p.addLine(to: CGPoint(x: rect.maxX, y: rect.midY))
        return p
    }
}

/// After a recording: what it was, its length, and its text once there
/// (Apple's preview first, then the PC's, swapped in place when it comes).
/// The state says which text it is: PREVIEW (yellow) while only the phone's
/// preview is there, AT THE PC / TRANSCRIBING while the PC has it, DONE (green)
/// once the PC's transcript is in. Tap opens it; × closes the card.
private struct ErgebnisAnzeige: View {
    @Environment(AppModel.self) private var model
    @Environment(RecordingController.self) private var recorder
    let z: RecordingController.Abgeschlossen
    let fehlerText: String?
    let fehler: (String?) -> Void

    var body: some View {
        let _ = (model.revision, recorder.vorschauStand)
        let transkript = z.recording.flatMap { model.detail($0)?.transcript }
        let text = transkript.flatMap { $0.text.isEmpty ? nil : $0.text }
        let s = stand(text: text != nil, vorab: transkript?.preview == true)
        VStack(alignment: .leading, spacing: 0) {
            PCKopf()
            HStack(spacing: 10) {
                Zustand(s.led, s.wort, verhalten: s.arbeitet ? .atmet : .steht, tinte: true)
                    .id(s.wort)
                    .transition(.opacity)
                Spacer(minLength: 8)
                Anzeige(uhr(ms: z.recordedMs), .s, farbe: T.muted,
                        gesprochen: Anzeige.gesprochen(sekunden: Int(z.recordedMs / 1000)))
                Button {
                    recorder.vergiss()
                    fehler(nil)
                } label: {
                    Image(systemName: "xmark")
                        .font(.system(size: 12, weight: .semibold))
                        .foregroundStyle(T.muted)
                        .frame(width: 44, height: 44)
                        .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .accessibilityLabel("Close")
            }
            .frame(height: 44)
            Button {
                if let id = z.recording { model.showRecording(id) }
            } label: {
                Group {
                    if let fehlerText {
                        Text(fehlerText).nvStil(.fein).foregroundStyle(T.signal).lineLimit(4)
                    } else if let text {
                        Text(text)
                            .font(.custom(Schrift.archivo300, size: 17, relativeTo: .body))
                            .foregroundStyle(T.ink)
                            .lineSpacing(2)
                            .lineLimit(4)
                            .multilineTextAlignment(.leading)
                    } else if recorder.isFinishing {
                        // only during the short handover into the archive;
                        // waiting for the PC, an error or offline is not "sichert"
                        HStack(spacing: 10) {
                            Lauflicht()
                            Beschriftung(String(localized: "saving"), farbe: T.ink)
                        }
                    } else {
                        Color.clear
                    }
                }
                .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .disabled(z.recording == nil)
            .accessibilityHint("Opens the recording.")
        }
    }

    private func stand(text: Bool, vorab: Bool) -> (led: Led.Farbe, wort: String, arbeitet: Bool) {
        let art = z.kind == .memo ? String(localized: "snippet") : z.kind.title.lowercased()
        if text, !vorab { return (.gruen, art, false) }
        if text { return (.gelb, [String(localized: "preview"), art].joined(separator: " · "), false) }
        return (.gelb, art, false)
    }
}

/// Under the result: COPY puts the text onto the iPhone's clipboard
/// (writing needs no permission; the paste prompt is the other app's),
/// the smaller "→ WERKSTATT-PC" onto the active PC's; with more than one
/// PC that key opens the choice.
private struct ZwischenablageTaste: View {
    @Environment(AppModel.self) private var model
    @Environment(\.haptikAn) private var haptikAn
    let z: RecordingController.Abgeschlossen
    let fehler: (String?) -> Void
    @State private var kopiert = false
    @State private var sendet = false
    @State private var gesendet = false

    private var text: String? {
        z.recording.flatMap { model.detail($0)?.transcript?.text }.flatMap { $0.isEmpty ? nil : $0 }
    }

    var body: some View {
        let pcs = model.zwischenablagePCs
        HStack(spacing: 8) {
            Button(action: kopieren) {
                HStack(spacing: 8) {
                    Image(systemName: kopiert ? "checkmark" : "doc.on.doc")
                        .font(.system(size: 13, weight: .semibold))
                    Text(kopiert ? String(localized: "copied") : String(localized: "copy")).nvStil(.label).lineLimit(1)
                }
                .padding(.horizontal, 16)
                .frame(maxWidth: .infinity, minHeight: 44)
            }
            .buttonStyle(TasteStyle(.primary, quittiert: kopiert))
            .disabled(text == nil)
            .accessibilityLabel(kopiert ? String(localized: "Copied") : String(localized: "Copy"))
            if !pcs.isEmpty {
                Group {
                    if pcs.count > 1 {
                        Menu {
                            ForEach(pcs, id: \.device) { node in
                                Button(node.active ? String(localized: "\(node.name) · active") : node.name) { senden(an: node) }
                            }
                        } label: {
                            pcInhalt(pcs.first(where: \.active)?.name ?? "pc", wahl: true)
                        }
                        .menuStyle(.button)
                    } else {
                        Button { senden(an: pcs[0]) } label: { pcInhalt(pcs[0].name, wahl: false) }
                    }
                }
                .buttonStyle(TasteStyle(quittiert: gesendet))
                .disabled(text == nil || sendet)
                .accessibilityLabel(gesendet ? String(localized: "In the PC's clipboard")
                    : String(localized: "To the clipboard of \(pcs.count > 1 ? String(localized: "a PC") : pcs[0].name)"))
            }
        }
        .dynamicTypeSize(...DynamicTypeSize.accessibility2)
        .haptik(.erfolg, trigger: kopiert)
    }

    private func pcInhalt(_ name: String, wahl: Bool) -> some View {
        HStack(spacing: 6) {
            if sendet {
                Lauflicht()
            } else {
                Image(systemName: gesendet ? "checkmark" : "arrow.right")
                    .font(.system(size: 12, weight: .semibold))
            }
            Text(name).nvStil(.label).lineLimit(1)
            if wahl {
                Image(systemName: "chevron.up.chevron.down").font(.system(size: 10, weight: .semibold))
            }
        }
        .padding(.horizontal, 12)
        .frame(minHeight: 44)
        .frame(maxWidth: 170)
        .fixedSize(horizontal: true, vertical: false)
    }

    private func kopieren() {
        guard let text else { return }
        Zwischenablage.kopiere(text)
        kopiert = true
        Task {
            try? await Task.sleep(for: .seconds(2))
            kopiert = false
        }
    }

    private func senden(an node: PairedNode) {
        guard let text else { return }
        sendet = true
        fehler(nil)
        Task {
            defer { sendet = false }
            do {
                try await model.inZwischenablage(text, auf: node)
                gesendet = true
                HaptikGeber.shared.spiele(.erfolg, an: haptikAn)
                try? await Task.sleep(for: .seconds(2.5))
                gesendet = false
            } catch {
                fehler(userMessage(error))
                HaptikGeber.shared.spiele(.fehler, an: haptikAn)
            }
        }
    }
}

/// The small MARKER key beside the disc (like a recorder's side button):
/// a tap sets a mark at the current time, a long press picks a word for it.
private struct MarkenTaste: View {
    @Environment(RecordingController.self) private var recorder
    @Environment(\.haptikAn) private var haptikAn

    var body: some View {
        Button {
            setze(nil)
        } label: {
            Text("marker")
                .nvStil(.label)
                .lineLimit(1)
                .fixedSize()
                .padding(.horizontal, 12)
                .frame(minWidth: 64, minHeight: 41)
        }
        .buttonStyle(TasteStyle())
        .contextMenu {
            // the stored labels stay as they are; the menu shows them translated
            ForEach(["wichtig", "aufgabe", "frage"], id: \.self) { wort in
                Button(Self.titel(wort)) { setze(wort) }
            }
        }
        .accessibilityLabel("Set marker")
        .accessibilityAction(named: "Marker important") { setze("wichtig") }
        .accessibilityAction(named: "Marker task") { setze("aufgabe") }
    }

    /// A marker label in the user's language.
    static func titel(_ label: String) -> String {
        switch label {
        case "wichtig": String(localized: "important")
        case "aufgabe": String(localized: "task")
        case "frage": String(localized: "question")
        default: label
        }
    }

    private func setze(_ label: String?) {
        recorder.marker(label: label)
        HaptikGeber.shared.spiele(.marke, an: haptikAn)
    }
}
