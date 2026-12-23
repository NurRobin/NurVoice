#if DEBUG
import Foundation
import NurVoiceKit
import SwiftUI

/// An invisible flicker in a corner (3 × 3 pt, white at 1 %, three grey
/// levels at 30 Hz): `simctl recordVideo` writes a frame only when the
/// display changes, and a calm stage would otherwise show up seconds late.
struct FilmFlimmern: View {
    var body: some View {
        TimelineView(.animation) { ctx in
            let stufe = Int(ctx.date.timeIntervalSinceReferenceDate * 30) % 3
            Color.white.opacity(0.01 * Double(stufe + 1)).frame(width: 3, height: 3)
        }
        .allowsHitTesting(false)
        .accessibilityHidden(true)
    }
}

/// Debug builds only: fixed content for screenshots of the screens,
/// chosen with the launch argument `-nvSample <scene>`. While a scene is
/// active the model shows this data instead of the core's.
///
///   erststart   no PC paired: the modem says "KEIN PC_"
///   koppeln     pairing sheet at "compare the code"
///   koppelnEntfernt  the same after the PC turned the code down: this device was removed there
///   scannen     pairing sheet at "scan the code", the camera off because of a second window (iPad)
///   gekoppelt   pairing sheet after the link: "LINK OK", all lamps lit
///   start       paired, idle recorder (solo)
///   tasteGedrueckt  idle recorder with the record key pressed down (stands there, for a close-up)
///   gehalten    solo, the key held: a snippet recording for 0:07
///   aufnahme    solo, latched: a long note recording for 4:31
///   ergebnis    solo, after a snippet: the PC's text, KOPIEREN and → PC (two PCs)
///   vorab       the same card while only the phone's preview is there and the PC works
///   pcfertig    the preview card; the PC's transcript arrives after 1.2 s
///   datenschutz the introduction's last step, the privacy switches
///   gespraech   conversation mode, idle, the PC added as microphone 2
///   gespraechlaeuft  a conversation recording for 12:08 with the PC as mic 2
///   einweisung  the recorder's tour, step 1 (hold)
///   jog         the detail with the jog wheel open
///   scheibezu   the detail with the disc small in the time row (as after scrolling)
///   detailvorab the detail with the phone's preview; the PC's version arrives after 1.2 s
///   export      the detail with "exportieren." open
///   geraet      a PC's page pushed from "stand." (three breadcrumbs)
///   geraete     settings page 01 geräte (breadcrumbs, (i) buttons)
///   sammlung    the collection with every row state and a running recording
///   stand       "stand." pushed from the collection
///   detailwartet the detail with only the phone's preview, at the PC in place 2, audio loading
///   standweg    "stand." with the PC out of reach: check time, the tried ways open
///   standprueft "stand." while the way is being checked
///   unterwegs   the collection with tries on a backoff, a busy PC, a cancel to undo
///   offline     the same without any network: nothing offers to send now
///   erweitert   settings page 08 erweitert, the PC refused the push handle
///   detail      the long note "Einkaufsliste nach Gängen" opened
///   einstellungen  the settings list (one permission missing)
///   aufnahmeseite  settings page 02 aufnahme (mode, disc, appearance, haptics)
///   uebertragung   settings page 03 übertragung
///   stadiumVorschau  just stopped: the phone's preview runs, the upload has begun, no text yet
///   stadiumUpload    the preview is in (VORAB text), the upload at 40 %
///   stadiumPC        uploaded, the PC works on it, still the VORAB text
///   stadiumFertig    the PC's transcript is in, every stage lit calmly
///   stadiumFehler    the preview is in, the upload failed
///   soloFehler   solo, idle, a long failure text under the time
///   gespraechFehler  a conversation recording with a failure text
///   stadiumAblauf    all of it one after the other, for the video (steps in `film`)
///   aktivitaet     Live Activity and Dynamic Island faces
///   widgets        lock and home screen widget faces
///   cloudgeraete   settings page 01 geräte with the cloud on (no PC): the row with its date
///   cloudwartet    the collection with cloud items: waiting, daily limit, at the cloud, done
///   cloudabo       settings page 01 geräte with the cloud and the subscription offered (price, free month)
///   cloudprobe     the collection with a job that waits for a subscription: "wartet" and the key "cloud"
///   verteilung     settings page 01 geräte with the measured numbers: four PCs (one computes only,
///                  one out of reach, one still measuring), two foreign machines (one switched on,
///                  one off) and the cloud on with its number
///   zuordnung      the pairing question: my pc or someone else's machine, preselected by the node's word
///   zuordnungBlatt the start sheet for paired PCs not asked about yet: one preselected, one open
///
/// The own devices (`SchwarmBeispiele`), on iPhone and iPad:
///   schwarm        seven devices and the cloud; schwarmUnten the same scrolled to the end
///   schwarmEinzeln this device alone, the cloud without a subscription
///   schwarmFehler  eight devices, the last exchange failed
///   schwarmEntfernt  the PCs no longer know this device
///   schwarmAlt     one device that says nothing about sharing
///   schwarmFern    another device, both rules locked; schwarmEigen this one
///   schwarmServer  a server with three tasks
///   schwarmAusstehend  a restriction not confirmed yet
///   schwarmEntfernen, schwarmErneuern  the two questions
///   schwarmListe   the collection with the sharing signs
///   schwarmAufnahme, schwarmEmpfangen  a recording of this device, one of another
///   schwarmLaden   its audio is being fetched so that it can be kept here
enum SampleData: String {
    case tasteGedrueckt, erststart, koppeln, koppelnEntfernt, scannen, gekoppelt, start, gehalten, aufnahme, ergebnis, vorab, pcfertig, gespraech,
         gespraechlaeuft, einweisung, datenschutz, jog, scheibezu, detailvorab, export, sammlung, stand, geraet,
         detail, einstellungen, geraete, aufnahmeseite, uebertragung, aktivitaet, widgets, detailwartet, standweg, standprueft, unterwegs, offline, erweitert,
         stadiumVorschau, stadiumUpload, stadiumPC, stadiumFertig, stadiumFehler, stadiumAblauf, soloFehler, gespraechFehler,
         cloudgeraete, cloudwartet, cloudabo, cloudprobe, verteilung, zuordnung, zuordnungBlatt,
         schwarm, schwarmUnten, schwarmEinzeln, schwarmFehler, schwarmEntfernt, schwarmAlt, schwarmFern, schwarmEigen, schwarmServer,
         schwarmAusstehend, schwarmEntfernen, schwarmErneuern, schwarmListe, schwarmAufnahme, schwarmEmpfangen,
         schwarmLaden

    static let active: SampleData? = UserDefaults.standard.string(forKey: "nvSample").flatMap(SampleData.init)

    /// The PC's transcript has "arrived" (scenes `pcfertig`, `detailvorab`).
    nonisolated(unsafe) static var pcDa = false

    /// The one recording of every scene: the running journal and the result
    /// card (and so the track on the disc) are about the same one.
    static let probeId = UUID()

    /// The step of the `stadiumAblauf` scene (index into `film`).
    nonisolated(unsafe) static var filmSchritt = 0

    /// What the stage bar is fed in one step of a recording's way: the
    /// journal, the preview and the one track the upload carries.
    struct Stufe {
        var journal: RecordingJournal.State
        var previewRunning = false
        var previewFinished = false
        var track: RecordingStageTrack?
        /// How long the video stays on this step.
        var sekunden: Double = 1
        /// The card has no text yet (the preview is still being made).
        var ohneText = false
        /// Only the phone's preview text is there, not the PC's.
        var vorab = true
    }

    /// The whole way for the video, as it really goes: the recording, then at
    /// the stop the upload is started and the phone's preview begins right
    /// after it, so both run side by side (the upload first without a
    /// percentage, then filling), the preview is in while the upload goes on,
    /// the PC works, done.
    static let film: [Stufe] = {
        func upload(_ sent: UInt64?, _ stage: StageKey = .uploading) -> RecordingStageTrack {
            .init(stage: stage, size: 100, sent: sent)
        }
        var f: [Stufe] = [
            Stufe(journal: .recording, sekunden: 4),
            // the stop: the upload is queued, the preview not begun yet
            Stufe(journal: .stopped, track: upload(nil), sekunden: 0.7, ohneText: true),
            // the preview runs, the upload is on its way, no bytes counted yet
            Stufe(journal: .stopped, previewRunning: true, track: upload(nil), sekunden: 1.2, ohneText: true),
        ]
        // the upload fills while the preview still runs
        for i in 1...12 {
            f.append(Stufe(journal: .stopped, previewRunning: true, track: upload(UInt64(i * 5)),
                           sekunden: 0.22, ohneText: true))
        }
        // the preview is in (its text appears), the upload goes on
        for i in 0...8 {
            f.append(Stufe(journal: .stopped, previewFinished: true, track: upload(UInt64(60 + i * 5)),
                           sekunden: i == 0 ? 1.4 : 0.25))
        }
        f.append(Stufe(journal: .stopped, previewFinished: true, track: upload(100), sekunden: 0.8))
        f.append(Stufe(journal: .stopped, previewFinished: true,
                       track: .init(stage: .transcribing, size: 100, pcConfirmed: true), sekunden: 2.5))
        f.append(Stufe(journal: .stopped, previewFinished: true,
                       track: .init(stage: .transcribed, size: 100, pcConfirmed: true), sekunden: 4, vorab: false))
        return f
    }()

    /// The stage bar's input of a `stadium…` scene; each state is one the
    /// app really reaches, and the card shows the text that belongs to it.
    var stufe: Stufe? {
        switch self {
        case .stadiumVorschau: Stufe(journal: .stopped, previewRunning: true,
                                     track: .init(stage: .uploading, size: 100), ohneText: true)
        case .stadiumUpload: Stufe(journal: .stopped, previewFinished: true, track: .init(stage: .uploading, size: 100, sent: 40))
        case .stadiumPC: Stufe(journal: .stopped, previewFinished: true,
                               track: .init(stage: .transcribing, size: 100, pcConfirmed: true))
        case .stadiumFertig: Stufe(journal: .stopped, previewFinished: true,
                                   track: .init(stage: .transcribed, size: 100, pcConfirmed: true), vorab: false)
        case .stadiumFehler: Stufe(journal: .stopped, previewFinished: true, track: .init(stage: .failed, size: 100))
        case .stadiumAblauf: Self.film[min(Self.filmSchritt, Self.film.count - 1)]
        default: nil
        }
    }

    /// The snippet card of the record screen.
    var mitErgebnis: Bool { [.ergebnis, .vorab, .pcfertig, .stadiumVorschau, .stadiumUpload,
                              .stadiumPC, .stadiumFertig, .stadiumFehler, .stadiumAblauf].contains(self) }
    /// No text yet: the preview is still being made.
    var ohneText: Bool { stufe?.ohneText ?? false }
    /// Only the phone's rougher preview is there (until `pcDa`).
    var nurVorab: Bool {
        if let s = stufe { return s.vorab }
        return ([.vorab, .pcfertig, .detailvorab, .detailwartet].contains(self)) && !Self.pcDa
    }

    var paired: Bool { self != .erststart && self != .koppeln && self != .koppelnEntfernt && self != .scannen && self != .gekoppelt && self != .zuordnung }
    var recording: Bool {
        [.aufnahme, .sammlung, .gehalten, .gespraechlaeuft, .gespraechFehler].contains(self)
            || (self == .stadiumAblauf && Self.filmSchritt == 0)
    }
    /// The recorder's mode key of the scene.
    var gespraech: Bool { self == .gespraech || self == .gespraechlaeuft || self == .gespraechFehler }

    static let node = PairedNode(
        device: "dev-werkstatt", name: "werkstatt-pc", roles: [.collection, .compute],
        addrs: ["https://192.0.2.20:7473"],
        tlsSha256: "a3f92c710b4e99d2c3b71e05f8a2d64417c9e0b2a6f1d3e8b5c4a7f0e9d2c1b3",
        irohId: "k7xq3mnd8r2v5p1h6w4c9t0y", relays: [], bridge: false, connectUrl: nil,
        pairedMs: ms(daysAgo: 30, 10, 0), active: true, own: true, claimsOwn: true, enabled: false)

    static let nas = PairedNode(
        device: "dev-nas", name: "nas", roles: [.router], addrs: ["https://192.0.2.5:7473"],
        tlsSha256: nil, irohId: nil, relays: [], bridge: true, connectUrl: nil, pairedMs: ms(daysAgo: 30, 10, 5), active: false,
        own: true, claimsOwn: true, enabled: false)

    static let laptop = PairedNode(
        device: "dev-laptop", name: "laptop", roles: [.collection, .compute], addrs: ["https://192.0.2.31:7473"],
        tlsSha256: nil, irohId: "p2c8w1nq6t4z0m3k5r7v9x2b", relays: [], bridge: false, connectUrl: nil,
        pairedMs: ms(daysAgo: 12, 9, 0), active: false, own: true, claimsOwn: true, enabled: false)

    static let gaming = PairedNode(
        device: "dev-gaming", name: "gaming-pc", roles: [.compute], addrs: ["https://192.0.2.44:7473"],
        tlsSha256: nil, irohId: nil, relays: [], bridge: false, connectUrl: nil,
        pairedMs: ms(daysAgo: 5, 20, 0), active: false, own: true, claimsOwn: true, enabled: false)

    /// Someone else's machines: a tester's node whose row is on, a review
    /// node that says it is the user's own while the user said otherwise.
    static let tester = PairedNode(
        device: "dev-tester", name: "tester-node", roles: [.compute], addrs: ["https://192.0.2.60:7473"],
        tlsSha256: nil, irohId: nil, relays: [], bridge: false, connectUrl: nil,
        pairedMs: ms(daysAgo: 3, 11, 0), active: false, own: false, claimsOwn: false, enabled: true)

    static let fremd = PairedNode(
        device: "dev-fremd", name: "review-node", roles: [.compute], addrs: ["https://192.0.2.61:7473"],
        tlsSha256: nil, irohId: nil, relays: [], bridge: false, connectUrl: nil,
        pairedMs: ms(daysAgo: 2, 15, 0), active: false, own: false, claimsOwn: true, enabled: false)

    /// The scenes of a phone that uses the cloud and has no PC.
    var nurCloud: Bool { self == .cloudgeraete || self == .cloudwartet || self == .cloudabo || self == .cloudprobe }

    /// What the store says in the subscription scenes.
    static let abo = SubscriptionTerms(productID: "sample.cloud.monthly", price: "4,99 €", unit: .month,
                                       freeIntro: (1, .month))

    var cloud: CloudSnapshot {
        if istSchwarm { return schwarmCloud }
        guard nurCloud || self == .verteilung else { return CloudSnapshot() }
        let until = Int64(Date().addingTimeInterval(24 * 86_400).timeIntervalSince1970)
        return CloudSnapshot(enabled: true, state: .valid(expiresAt: until), grantClass: self == .cloudabo || self == .cloudprobe ? "trial" : "beta",
                             processor: self == .cloudabo || self == .cloudprobe ? "groq" : "media")
    }

    var nodes: [PairedNode] {
        if istSchwarm { return schwarmNodes }
        guard paired, !nurCloud else { return [] }
        if self == .verteilung { return [Self.node, Self.gaming, Self.laptop, Self.nas, Self.tester, Self.fremd] }
        if self == .zuordnungBlatt {
            var offen = Self.gaming
            offen.claimsOwn = nil
            return [Self.node, offen].map { var n = $0; n.own = nil; return n }
        }
        return mitErgebnis ? [Self.node, Self.laptop, Self.nas] : [Self.node, Self.nas]
    }

    /// The user's devices with the number measured for each.
    var devices: [DeviceInfo] {
        func info(_ n: PairedNode, computeOnly: Bool = false, reachable: Bool = true, minute: Double?) -> DeviceInfo {
            DeviceInfo(id: n.device, name: n.name, role: computeOnly ? .computeOnly : .full, paired: true,
                       active: n.active, listed: n.own == true, reachable: reachable, measuring: minute == nil,
                       rate: minute.map { 60 / $0 }, minuteS: minute, own: n.own, claimsOwn: n.claimsOwn, enabled: n.enabled)
        }
        if self == .verteilung {
            return [info(Self.node, minute: 3),
                    info(Self.gaming, computeOnly: true, minute: 1),
                    info(Self.laptop, minute: nil),
                    info(Self.nas, reachable: false, minute: 22),
                    info(Self.tester, computeOnly: true, minute: 6),
                    info(Self.fremd, reachable: false, minute: nil)]
        }
        return nodes.map { info($0, minute: $0.active ? 3 : istSchwarm ? 7 : nil) }
    }

    /// The places a job may go: the cloud, when it is on.
    var places: [PlaceCandidate] {
        guard cloud.enabled else { return [] }
        return [PlaceCandidate(id: "cloud", name: "cloud", kind: .cloud, role: .full, reachable: true,
                               measuring: false, rate: 50, minuteS: 2)]
    }

    /// The collection scenes about the way to the PC.
    var mitWeg: Bool { self == .unterwegs || self == .offline }

    var route: RouteInfo? {
        guard paired, self != .standweg, self != .schwarmEinzeln else { return nil }
        return RouteInfo(path: .homeNetwork, irohDirect: nil, route: "https://192.0.2.20:7473", baseUrl: "https://192.0.2.20:7473",
                         pinnedSha256: nil, nodeName: istSchwarm ? "Atelier" : "werkstatt-pc", roles: [.collection, .compute], queueLen: 0,
                         busy: false, model: "whisper turbo q8", speakers: true, hosts: [], checkedMs: Self.ms(daysAgo: 0, 14, 30), tried: [])
    }

    var recordings: [RecordingSummary] {
        if istSchwarm { return schwarmAufnahmen }
        guard paired else { return [] }
        return [
            Self.summary("r-vermieter", .memo, Self.ms(daysAgo: 0, 13, 5), 18_000, title: nil,
                         excerpt: "rückruf beim vermieter wegen der heizung, am besten vor freitag",
                         model: "ios-speech", stage: .recorded),
            Self.summary("r-notiz", .note, Self.ms(daysAgo: 0, 11, 20), 724_000, title: nil, excerpt: nil,
                         model: nil, stage: .uploading),
            Self.summary("r-einkauf", .note, Self.ms(daysAgo: 0, 9, 47), 271_000, title: "Einkaufsliste nach Gängen",
                         excerpt: "Idee für die Einkaufsliste: nach den Gängen im Markt sortieren",
                         model: mitWeg ? "ios-speech" : "whisper turbo q8", stage: mitWeg ? .waiting : .summarized,
                         tags: ["haushalt", "idee"]),
            Self.summary("r-start", .meeting, Self.ms(daysAgo: 1, 22, 47), 1_920_000, title: "Richtung für die Startseite",
                         excerpt: "Sam: Okay, dann gehen wir die Startseite an", model: "whisper turbo q8",
                         stage: .summarized),
            Self.summary("r-release", .memo, Self.ms(daysAgo: 1, 17, 2), 42_000, title: nil,
                         excerpt: "der release läuft sauber durch, nur die migration braucht noch",
                         model: "ios-speech", stage: .transcribing),
            Self.summary("r-probe", .memo, Self.ms(daysAgo: 0, 8, 10), 9_000, title: nil,
                         excerpt: "probe, eins zwei", model: mitWeg ? "ios-speech" : "whisper turbo q8",
                         stage: mitWeg ? .cancelled : .transcribed),
        ]
    }

    var queue: [QueueItem] {
        if istSchwarm { return [] }
        guard paired else { return [] }
        if self == .cloudprobe {
            let tag = UInt64(Date().addingTimeInterval(24 * 3600).timeIntervalSince1970 * 1000)
            var probe = Self.item(6, "r-vermieter", .waiting, blocked: .cloudWaiting, size: 410_000, origin: CloudWords.origin)
            probe.retryAtMs = tag
            probe.waitReason = .trialUsed
            return [probe,
                    Self.item(4, "r-einkauf", .summarized, updated: Self.ms(daysAgo: 0, 9, 52), origin: CloudWords.origin),
                    Self.item(5, "r-probe", .transcribed, updated: Self.ms(daysAgo: 0, 8, 11), origin: CloudWords.origin)]
        }
        if self == .cloudwartet {
            let bald = UInt64(Date().addingTimeInterval(12 * 60).timeIntervalSince1970 * 1000)
            let morgen = UInt64(Date().addingTimeInterval(9 * 3600).timeIntervalSince1970 * 1000)
            var wartet = Self.item(6, "r-vermieter", .recorded, blocked: .cloudWaiting, size: 410_000)
            wartet.retryAtMs = bald
            var grenze = Self.item(1, "r-notiz", .recorded, blocked: .cloudWaiting, size: 11_900_000)
            grenze.retryAtMs = morgen
            return [grenze, wartet,
                    Self.item(3, "r-release", .waiting, origin: CloudWords.origin),
                    Self.item(4, "r-einkauf", .summarized, updated: Self.ms(daysAgo: 0, 9, 52), origin: CloudWords.origin),
                    Self.item(5, "r-probe", .transcribed, updated: Self.ms(daysAgo: 0, 8, 11), origin: CloudWords.origin)]
        }
        if mitWeg || self == .standweg {
            let gleich = UInt64(Date().addingTimeInterval(23 * 60).timeIntervalSince1970 * 1000)
            let vorbei = UInt64(Date().addingTimeInterval(-60).timeIntervalSince1970 * 1000)
            var anruf = Self.item(6, "r-vermieter", .recorded, blocked: self == .offline ? .noNetwork : .nodeOffline,
                                  size: 410_000)
            anruf.attempts = 2
            anruf.retryAtMs = self == .offline ? vorbei : gleich
            var notiz = Self.item(1, "r-notiz", .uploading, size: 11_900_000, sent: 4_100_000)
            if self == .offline { notiz.blocked = .noNetwork }
            let einkauf = Self.item(4, "r-einkauf", .waiting, blocked: .nodeBusy, position: 1)
            return [notiz, anruf, einkauf, Self.item(7, "r-probe", .cancelled),
                    Self.item(3, "r-release", .transcribing, progress: 0.4)]
        }
        return [
            Self.item(1, "r-notiz", .uploading, size: 11_900_000, sent: 7_380_000),
            mitErgebnis && self != .ergebnis
                ? Self.item(2, "r-vermieter", nurVorab ? .transcribing : .transcribed, progress: 0.6)
                : Self.item(2, "r-vermieter", .recorded, blocked: .waitingForWifi, size: 410_000),
            Self.item(3, "r-release", .transcribing, progress: 0.4),
            self == .detailwartet
                ? Self.item(4, "r-einkauf", .waiting, position: 1)
                : Self.item(4, "r-einkauf", .summarized, updated: Self.ms(daysAgo: 0, 9, 52)),
            Self.item(5, "r-probe", .transcribed, updated: Self.ms(daysAgo: 0, 8, 11)),
        ]
    }

    /// The opened recording of the `detail` scene, with two transcript
    /// versions, one mark and a summary.
    func detail(_ id: String) -> RecordingDetail? {
        if istSchwarm { return schwarmDetail(id) }
        if mitErgebnis, id == "r-vermieter" { return Self.vermieter(vorab: nurVorab, ohneText: ohneText) }
        guard [.detail, .sammlung, .stand, .jog, .scheibezu, .detailvorab, .detailwartet, .export].contains(self),
              var s = recordings.first(where: { $0.id == id }) else { return nil }
        guard id == "r-einkauf" else { return nil }
        s.title = "Einkaufsliste nach Gängen sortieren"
        let segmente = [
            SegmentView(startMs: 0, endMs: 6_000, text: "Idee für die Einkaufsliste: die Sachen nach den Gängen im Supermarkt sortieren.",
                        speaker: nil, speakerName: nil),
            SegmentView(startMs: 6_000, endMs: 72_000, text: "Beim Einkaufen hakt man sie dann der Reihe nach ab.",
                        speaker: nil, speakerName: nil),
            SegmentView(startMs: 72_000, endMs: 90_000, text: "Außerdem soll die Liste zeigen, wer zuletzt etwas hinzugefügt hat, und Mengen als Zahl führen.",
                        speaker: nil, speakerName: nil),
        ]
        let text = segmente.map(\.text).joined(separator: " ")
        let neu = TranscriptView(id: "t2", model: "whisper turbo q8", preview: false, language: "de", text: text,
                                 segments: segmente, place: "werkstatt-pc")
        let vorab = TranscriptView(id: "t1", model: "ios-speech", preview: true, language: "de", text: text,
                                   segments: segmente, place: nil)
        let nurVorab = self.nurVorab
        return RecordingDetail(
            summary: s, source: "ios", language: "de", notes: nil, noteConflicts: [],
            transcript: nurVorab ? vorab : neu,
            transcripts: nurVorab ? [vorab] : [neu, vorab],
            latestSummary: SummaryView(id: "s1", model: "whisper turbo q8",
                                       text: "Die Einkaufsliste soll nach Gängen im Markt sortiert sein.",
                                       actionItems: ["Gänge des Markts aufschreiben"], openQuestions: []),
            markers: [MarkerView(id: "m1", atMs: 72_000, label: nil), MarkerView(id: "m2", atMs: 220_000, label: nil)],
            tracks: [], speakerNames: [:], keepAudio: false)
    }

    /// The snippet of the record screen's card: the PC's transcript, or
    /// only the phone's rougher preview.
    static func vermieter(vorab: Bool, ohneText: Bool = false) -> RecordingDetail {
        let text = "ruf morgen den vermieter wegen der heizung an und frag nach dem termin für den schornsteinfeger."
        let roh = "ruf morgen den vermieter wegen der heizung an und frag nach dem termin für den schornstein feger"
        if ohneText {
            let leer = summary("r-vermieter", .memo, ms(daysAgo: 0, 14, 28), 18_000, title: nil, excerpt: nil,
                               model: nil, stage: .recorded)
            return RecordingDetail(summary: leer, source: "ios", language: "de", notes: nil, noteConflicts: [],
                                   transcript: nil, transcripts: [], latestSummary: nil, markers: [], tracks: [],
                                   speakerNames: [:], keepAudio: false)
        }
        let s = summary("r-vermieter", .memo, ms(daysAgo: 0, 14, 28), 18_000, title: nil, excerpt: vorab ? roh : text,
                        model: vorab ? "ios-speech" : "whisper turbo q8", stage: vorab ? .transcribing : .transcribed)
        let pc = TranscriptView(id: "t-v", model: "whisper turbo q8", preview: false, language: "de", text: text,
                                segments: [SegmentView(startMs: 0, endMs: 18_000, text: text, speaker: nil,
                                                       speakerName: nil)], place: "werkstatt-pc")
        let iphone = TranscriptView(id: "t-v0", model: "ios-speech", preview: true, language: "de", text: roh,
                                    segments: [SegmentView(startMs: 0, endMs: 18_000, text: roh, speaker: nil,
                                                           speakerName: nil)], place: nil)
        return RecordingDetail(summary: s, source: "ios", language: "de", notes: nil, noteConflicts: [],
                               transcript: vorab ? iphone : pc, transcripts: vorab ? [iphone] : [pc, iphone],
                               latestSummary: nil, markers: [], tracks: [], speakerNames: [:], keepAudio: false)
    }

    /// The finished recording of the `ergebnis` scene.
    var zuletzt: RecordingController.Abgeschlossen? {
        guard mitErgebnis else { return nil }
        // the film's recording is the long note it was recorded as
        let lang = self == .stadiumAblauf
        return .init(journal: Self.probeId, kind: lang ? .note : .memo, recordedMs: lang ? 271_000 : 18_000,
                     recording: "r-vermieter")
    }

    /// A speech-like level curve at the player's resolution: syllables,
    /// words and pauses between them.
    static func wellen(dauerMs: UInt64) -> [Float] {
        (0..<PlayerModel.wellenAnzahl(dauerMs: dauerMs)).map { i in sprache(Double(i) / 8) }
    }

    static func sprache(_ s: Double) -> Float {
        func hash(_ n: Double) -> Double { let x = sin(n * 127.1 + 311.7) * 43758.5453; return x - x.rounded(.down) }
        let wort = (s / 1.9).rounded(.down)
        if hash(wort * 3.1) < 0.18 { return 0.03 }
        let silbe = max(0, sin(s * .pi * 4.6 + hash(wort) * 6))
        let b = hash((s * 8).rounded(.down) * 1.7)
        return Float(min(1, 0.15 + 0.85 * pow(silbe, 0.7) * (0.45 + 0.55 * b) * (0.6 + 0.4 * hash(wort * 7.7))))
    }

    /// The track of the 18 s snippet the result scenes show on the disc.
    static var probeSpur: [Float] {
        (0..<180).map { sprache(Double($0) / 10) * 0.5 }
    }

    /// The running recording: a long note started 4:31 ago with two marks.
    var journal: RecordingJournal? {
        guard recording else { return nil }
        let now = nowMs()
        if self == .gehalten {
            var j = RecordingJournal(id: Self.probeId, kind: .memo, startedMs: now - 7_000)
            _ = j.beginPiece(at: now - 7_000, fileExtension: "aac")
            return j
        }
        if self == .gespraechlaeuft || self == .gespraechFehler {
            var j = RecordingJournal(id: Self.probeId, kind: .meeting, startedMs: now - 728_000, origin: SecondMic.origin)
            _ = j.beginPiece(at: now - 728_000, fileExtension: "aac")
            j.addMarker(at: now - 300_000)
            j.addMarker(at: now - 5_000)
            return j
        }
        let start = now - 271_000
        var j = RecordingJournal(id: Self.probeId, kind: .note, startedMs: start)
        _ = j.beginPiece(at: start, fileExtension: "aac")
        _ = j.rotateSegment(at: start + 90_000, fileExtension: "aac")
        _ = j.rotateSegment(at: start + 180_000, fileExtension: "aac")
        j.addMarker(at: start + 72_000)
        j.addMarker(at: start + 267_000)
        return j
    }

    /// A level track already full of speech, a short pause, one clipping bar.
    static var pegelVerlauf: [Float] {
        (0..<1110).map { sprache(Double($0) / 10) * 0.5 } + (0..<90).map { (i: Int) -> Float in
            if i == 80 { return 0.95 }
            if (18...21).contains(i) { return 0 }
            let a: Double = abs(sin(Double(i) * 0.37))
            let b: Double = abs(sin(Double(i) * 0.11 + 1))
            return Float(0.05 + 0.4 * a * b)
        }
    }

    /// The ways the `standweg` check tried, as the core writes them.
    static let versuchteWege = [
        "lan https://192.0.2.20:7473: timeout",
        "url https://198.51.100.7:7473: no_route (network is unreachable)",
        "iroh iroh:k7xq3mnd8r2v: unreachable (no relay answered)",
    ]

    // MARK: helpers

    static func ms(daysAgo: Int, _ hour: Int, _ minute: Int) -> UInt64 {
        let cal = Calendar.current
        let day = cal.date(byAdding: .day, value: -daysAgo, to: cal.startOfDay(for: .now))!
        let date = cal.date(bySettingHour: hour, minute: minute, second: 0, of: day)!
        return UInt64(date.timeIntervalSince1970 * 1000)
    }

    private static func summary(_ id: String, _ kind: RecordingKind, _ started: UInt64, _ duration: UInt64,
                                title: String?, excerpt: String?, model: String?, stage: QueueStage,
                                tags: [String] = []) -> RecordingSummary {
        RecordingSummary(id: id, kind: kind, startedMs: started, durationMs: duration, title: title, project: nil,
                         tags: tags, deleted: false, transcriptModel: model, hasSummary: stage == .summarized,
                         conflicts: 0, excerpt: excerpt, audioOnDevice: true, queueStage: stage,
                         share: RecordingShare(recording: id, shared: nil, overrideShared: nil, editable: false,
                                               madeHere: true, origin: nil, originName: nil))
    }

    private static func item(_ id: Int64, _ recording: String, _ stage: QueueStage, blocked: BlockReason? = nil,
                             size: UInt64 = 0, sent: UInt64 = 0, progress: Float? = nil,
                             position: UInt32? = nil, updated: UInt64? = nil, origin: String? = nil) -> QueueItem {
        let created = ms(daysAgo: 0, 11, 20)
        return QueueItem(id: id, job: "job-\(id)", recording: recording, track: nil, stage: stage, blocked: blocked,
                         detail: nil, urgent: false, size: size, sent: sent, position: position, progress: progress,
                         attempts: 0, via: .direct, nodeConfirmed: stage == .transcribing || stage == .transcribed || stage == .summarized,
                         failureOrigin: nil, createdMs: created, updatedMs: updated ?? created, retryAtMs: nil,
                         origin: origin, waitReason: nil)
    }
}
#endif
