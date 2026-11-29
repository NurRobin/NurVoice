#if DEBUG
import Foundation
import NurVoiceKit

/// Debug builds only: fixed content for screenshots of the screens,
/// chosen with the launch argument `-nvSample <scene>`. While a scene is
/// active the model shows this data instead of the core's.
///
///   erststart   no PC paired: the modem says "KEIN PC_"
///   koppeln     pairing sheet at "compare the code"
///   gekoppelt   pairing sheet after the link: "LINK OK", all lamps lit
///   start       paired, idle recorder (solo)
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
///   aktivitaet     Live Activity and Dynamic Island faces
///   widgets        lock and home screen widget faces
enum SampleData: String {
    case erststart, koppeln, gekoppelt, start, gehalten, aufnahme, ergebnis, vorab, pcfertig, gespraech,
         gespraechlaeuft, einweisung, datenschutz, jog, scheibezu, detailvorab, export, sammlung, stand, geraet,
         detail, einstellungen, geraete, aufnahmeseite, uebertragung, aktivitaet, widgets, detailwartet, standweg, standprueft, unterwegs, offline, erweitert

    static let active: SampleData? = UserDefaults.standard.string(forKey: "nvSample").flatMap(SampleData.init)

    /// The PC's transcript has "arrived" (scenes `pcfertig`, `detailvorab`).
    nonisolated(unsafe) static var pcDa = false

    /// The snippet card of the record screen.
    var mitErgebnis: Bool { [.ergebnis, .vorab, .pcfertig].contains(self) }
    /// Only the phone's preview is there (until `pcDa`).
    var nurVorab: Bool {
        (self == .vorab || self == .pcfertig || self == .detailvorab || self == .detailwartet) && !Self.pcDa
    }

    var paired: Bool { self != .erststart && self != .koppeln && self != .gekoppelt }
    var recording: Bool { [.aufnahme, .sammlung, .gehalten, .gespraechlaeuft].contains(self) }
    /// The recorder's mode key of the scene.
    var gespraech: Bool { self == .gespraech || self == .gespraechlaeuft }

    static let node = PairedNode(
        device: "dev-werkstatt", name: "werkstatt-pc", roles: [.collection, .compute],
        addrs: ["https://192.0.2.20:7473"],
        tlsSha256: "a3f92c710b4e99d2c3b71e05f8a2d64417c9e0b2a6f1d3e8b5c4a7f0e9d2c1b3",
        irohId: "k7xq3mnd8r2v5p1h6w4c9t0y", relays: [], bridge: false, connectUrl: nil,
        pairedMs: ms(daysAgo: 30, 10, 0), active: true)

    static let nas = PairedNode(
        device: "dev-nas", name: "nas", roles: [.router], addrs: ["https://192.0.2.5:7473"],
        tlsSha256: nil, irohId: nil, relays: [], bridge: true, connectUrl: nil, pairedMs: ms(daysAgo: 30, 10, 5), active: false)

    static let laptop = PairedNode(
        device: "dev-laptop", name: "laptop", roles: [.collection, .compute], addrs: ["https://192.0.2.31:7473"],
        tlsSha256: nil, irohId: "p2c8w1nq6t4z0m3k5r7v9x2b", relays: [], bridge: false, connectUrl: nil,
        pairedMs: ms(daysAgo: 12, 9, 0), active: false)

    var nodes: [PairedNode] {
        guard paired else { return [] }
        return mitErgebnis ? [Self.node, Self.laptop, Self.nas] : [Self.node, Self.nas]
    }

    /// The collection scenes about the way to the PC.
    var mitWeg: Bool { self == .unterwegs || self == .offline }

    var route: RouteInfo? {
        guard paired, self != .standweg else { return nil }
        return RouteInfo(path: .homeNetwork, irohDirect: nil, route: "https://192.0.2.20:7473", baseUrl: "https://192.0.2.20:7473",
                         pinnedSha256: nil, nodeName: "werkstatt-pc", roles: [.collection, .compute], queueLen: 0,
                         busy: false, model: "whisper turbo q8", speakers: true, hosts: [], checkedMs: Self.ms(daysAgo: 0, 14, 30), tried: [])
    }

    var recordings: [RecordingSummary] {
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
        guard paired else { return [] }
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
        if mitErgebnis, id == "r-vermieter" { return Self.vermieter(vorab: nurVorab) }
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
                                 segments: segmente)
        let vorab = TranscriptView(id: "t1", model: "ios-speech", preview: true, language: "de", text: text,
                                   segments: segmente)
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
    static func vermieter(vorab: Bool) -> RecordingDetail {
        let text = "ruf morgen den vermieter wegen der heizung an und frag nach dem termin für den schornsteinfeger."
        let roh = "ruf morgen den vermieter wegen der heizung an und frag nach dem termin für den schornstein feger"
        let s = summary("r-vermieter", .memo, ms(daysAgo: 0, 14, 28), 18_000, title: nil, excerpt: vorab ? roh : text,
                        model: vorab ? "ios-speech" : "whisper turbo q8", stage: vorab ? .transcribing : .transcribed)
        let pc = TranscriptView(id: "t-v", model: "whisper turbo q8", preview: false, language: "de", text: text,
                                segments: [SegmentView(startMs: 0, endMs: 18_000, text: text, speaker: nil,
                                                       speakerName: nil)])
        let iphone = TranscriptView(id: "t-v0", model: "ios-speech", preview: true, language: "de", text: roh,
                                    segments: [SegmentView(startMs: 0, endMs: 18_000, text: roh, speaker: nil,
                                                           speakerName: nil)])
        return RecordingDetail(summary: s, source: "ios", language: "de", notes: nil, noteConflicts: [],
                               transcript: vorab ? iphone : pc, transcripts: vorab ? [iphone] : [pc, iphone],
                               latestSummary: nil, markers: [], tracks: [], speakerNames: [:], keepAudio: false)
    }

    /// The finished recording of the `ergebnis` scene.
    var zuletzt: RecordingController.Abgeschlossen? {
        mitErgebnis ? .init(journal: UUID(), kind: .memo, recordedMs: 18_000, recording: "r-vermieter") : nil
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

    /// The running recording: a long note started 4:31 ago with two marks.
    var journal: RecordingJournal? {
        guard recording else { return nil }
        let now = nowMs()
        if self == .gehalten {
            var j = RecordingJournal(kind: .memo, startedMs: now - 7_000)
            _ = j.beginPiece(at: now - 7_000, fileExtension: "aac")
            return j
        }
        if self == .gespraechlaeuft {
            var j = RecordingJournal(kind: .meeting, startedMs: now - 728_000, origin: SecondMic.origin)
            _ = j.beginPiece(at: now - 728_000, fileExtension: "aac")
            j.addMarker(at: now - 300_000)
            j.addMarker(at: now - 5_000)
            return j
        }
        let start = now - 271_000
        var j = RecordingJournal(kind: .note, startedMs: start)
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
                         conflicts: 0, excerpt: excerpt, audioOnDevice: true, queueStage: stage)
    }

    private static func item(_ id: Int64, _ recording: String, _ stage: QueueStage, blocked: BlockReason? = nil,
                             size: UInt64 = 0, sent: UInt64 = 0, progress: Float? = nil,
                             position: UInt32? = nil, updated: UInt64? = nil) -> QueueItem {
        let created = ms(daysAgo: 0, 11, 20)
        return QueueItem(id: id, job: "job-\(id)", recording: recording, track: nil, stage: stage, blocked: blocked,
                         detail: nil, urgent: false, size: size, sent: sent, position: position, progress: progress,
                         attempts: 0, via: .direct, createdMs: created, updatedMs: updated ?? created, retryAtMs: nil)
    }
}
#endif
