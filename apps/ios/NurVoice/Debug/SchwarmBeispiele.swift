#if DEBUG
import Foundation
import NurVoiceKit
import UIKit

/// The own devices of the `schwarm…` scenes, on an iPhone and on an iPad:
/// every kind, both rules in every state, a device long gone.
extension SampleData {
    var istSchwarm: Bool { rawValue.hasPrefix("schwarm") }

    private static var pad: Bool { UIDevice.current.userInterfaceIdiom == .pad }

    /// Whether this copy counts as one from TestFlight. The iPhone scenes
    /// do, the iPad has the subscription, and a single device has neither.
    var ausTestFlight: Bool? { istSchwarm ? self != .schwarmEinzeln && !Self.pad : true }

    var schwarmCloud: CloudSnapshot {
        guard self != .schwarmEinzeln else { return CloudSnapshot() }
        let until = Int64(Date().addingTimeInterval(24 * 86_400).timeIntervalSince1970)
        return CloudSnapshot(enabled: true, state: .valid(expiresAt: until), grantClass: Self.pad ? "subscription" : "beta",
                             processor: "media")
    }

    var schwarm: [SwarmMember] {
        guard istSchwarm else {
            let here = SwarmMember(id: "dev-hier", name: Self.pad ? "ipad" : "iphone", local: true, kind: Self.pad ? "ipad" : "iphone",
                                   profile: "mobile", tasks: ["record", "collection"], reachable: true)
            return [here] + SwarmMember.all(listed: [], devices: devices, nodes: nodes, route: route != nil)
        }
        let kiesel = Self.eigenes("s-kiesel", "Kiesel", "iphone", local: !Self.pad)
        let folio = Self.eigenes("s-folio", "Folio", "ipad", local: Self.pad)
        let hier = Self.pad ? folio : kiesel
        if self == .schwarmEinzeln { return [hier] }
        var atelier = Self.eigenes("s-atelier", "Atelier", "pc")
        if self == .schwarmAusstehend || self == .schwarmFehler {
            atelier.shareNew = false
            atelier.sharePending = true
        }
        var falter = Self.eigenes("s-falter", "Falter", "laptop", seen: Self.ms(daysAgo: 0, 8, 15))
        falter.shareNew = false
        falter.receive = false
        var mohn = Self.eigenes("s-mohn", "Mohn", "iphone")
        if self == .schwarmAlt || self == .schwarmFehler {
            mohn.shareNew = nil
            mohn.receive = nil
            mohn.editable = false
        } else {
            mohn.receive = false
        }
        var alle = [hier, atelier, Self.pad ? kiesel : folio, falter,
                    Self.server("s-echo", "Echo", "gpu", ["compute"]),
                    Self.server("s-lotse", "Lotse", "gateway", ["router"]), mohn]
        if self == .schwarmFehler || self == .schwarmServer {
            var depot = Self.server("s-depot", "Depot", "home", ["compute", "router", "collection"])
            depot.reachable = false
            depot.lastSeenMs = Self.damals
            alle.append(depot)
        }
        // like the core: contact is known only with the devices this one is paired with
        let gekoppelt = Set(schwarmNodes.map(\.device))
        return alle.map { m in
            guard !m.local, !gekoppelt.contains(m.id) else { return m }
            var m = m
            m.reachable = nil
            m.lastSeenMs = nil
            return m
        }
    }

    /// August 12, 2025, 17:40.
    private static var damals: UInt64 {
        UInt64(Calendar.current.date(from: DateComponents(year: 2025, month: 8, day: 12, hour: 17, minute: 40))!
            .timeIntervalSince1970 * 1000)
    }

    private static func eigenes(_ id: String, _ name: String, _ kind: String, seen: UInt64? = nil,
                               local: Bool = false) -> SwarmMember {
        let mobil = kind == "iphone" || kind == "ipad"
        return SwarmMember(id: id, name: name, local: local, kind: kind, profile: mobil ? "mobile" : "desktop",
                           tasks: mobil ? ["record", "collection"] : ["collection", "compute"],
                           reachable: seen == nil, lastSeenMs: seen, shareNew: true, receive: true, editable: true)
    }

    private static func server(_ id: String, _ name: String, _ profile: String, _ tasks: [String]) -> SwarmMember {
        SwarmMember(id: id, name: name, kind: "server", profile: profile, tasks: tasks, reachable: true)
    }

    var schwarmAbgleich: SwarmSync {
        guard istSchwarm, self != .schwarmEinzeln else { return SwarmSync(running: false, lastOkMs: nil, failures: []) }
        // those that are off are named, the others went through
        let aus = schwarm.filter { $0.reachable == false }.map {
            SwarmSyncFailure(device: $0.id, name: $0.name, reason: "unreachable", block: nil, status: nil,
                             message: "no answer in time", atMs: Self.ms(daysAgo: 0, 10, 28))
        }
        if self == .schwarmEntfernt {
            return SwarmSync(running: false, lastOkMs: Self.ms(daysAgo: 0, 8, 15), failures: [
                SwarmSyncFailure(device: "s-atelier", name: "Atelier", reason: "failed", block: .tokenInvalid, status: 401,
                                 message: "HTTP 401", atMs: Self.ms(daysAgo: 0, 8, 40)),
            ] + aus)
        }
        guard self == .schwarmFehler else {
            return SwarmSync(running: false, lastOkMs: Self.ms(daysAgo: 0, 10, 28), failures: aus)
        }
        return SwarmSync(running: false, lastOkMs: Self.ms(daysAgo: 0, 8, 15), failures: [
            SwarmSyncFailure(device: "s-atelier", name: "Atelier", reason: "failed", block: nil, status: 500,
                             message: "HTTP 500", atMs: Self.ms(daysAgo: 0, 8, 40)),
        ] + aus)
    }

    var offenesGeraet: String {
        switch self {
        case .schwarmEigen, .schwarmErneuern: Self.pad ? "s-folio" : "s-kiesel"
        case .schwarmServer: "s-depot"
        case .schwarmEntfernen: "s-echo"
        case .schwarmAusstehend: "s-atelier"
        default: "s-falter"
        }
    }

    // MARK: what the phone is paired with

    var schwarmNodes: [PairedNode] {
        guard self != .schwarmEinzeln else { return [] }
        var atelier = Self.node
        atelier.device = "s-atelier"
        atelier.name = "Atelier"
        var falter = Self.laptop
        falter.device = "s-falter"
        falter.name = "Falter"
        func server(_ id: String, _ name: String, _ roles: [Role]) -> PairedNode {
            var n = Self.nas
            n.device = id
            n.name = name
            n.roles = roles
            return n
        }
        var nordlicht = Self.tester
        nordlicht.device = "s-nordlicht"
        nordlicht.name = "Nordlicht"
        return [atelier, falter, server("s-echo", "Echo", [.compute]), server("s-lotse", "Lotse", [.router])]
            + (self == .schwarmFehler || self == .schwarmServer
                ? [server("s-depot", "Depot", [.compute, .router, .collection])] : [])
            + [nordlicht]
    }

    // MARK: recordings

    private static func aufnahme(_ id: String, _ kind: RecordingKind, _ started: UInt64, _ duration: UInt64, _ title: String,
                                 _ excerpt: String, shared: Bool, von: (id: String, name: String)? = nil) -> RecordingSummary {
        RecordingSummary(id: id, kind: kind, startedMs: started, durationMs: duration, title: title, project: nil, tags: [],
                         deleted: false, transcriptModel: "whisper turbo q8", hasSummary: false, conflicts: 0, excerpt: excerpt,
                         audioOnDevice: true, queueStage: nil,
                         share: RecordingShare(recording: id, shared: shared, overrideShared: nil, editable: von == nil,
                                               madeHere: von == nil, origin: von?.id, originName: von?.name))
    }

    /// Invented recordings: local, shared, and one from another device.
    var schwarmAufnahmen: [RecordingSummary] {
        let anderes = Self.pad ? (id: "s-kiesel", name: "Kiesel") : (id: "s-folio", name: "Folio")
        return [
            Self.aufnahme("s-licht", .memo, Self.ms(daysAgo: 0, 10, 24), 136_000, "Lichtprobe",
                          "Die kleine Bühne steht jetzt am Fenster.", shared: false),
            Self.aufnahme("s-woche", .meeting, Self.ms(daysAgo: 0, 9, 40), 872_000, "Wochenplanung",
                          "Am Mittwoch kommt der Stoff für die Vorhänge.", shared: true),
            Self.aufnahme("s-aufbau", .memo, Self.ms(daysAgo: 0, 8, 15), 48_000, "Aufbau",
                          "Für die Stellwände brauchen wir vier Klemmen.", shared: true, von: anderes),
            Self.aufnahme("s-tonspur", .memo, Self.ms(daysAgo: 1, 17, 50), 85_000, "Neue Tonspur",
                          "Erst die Stadtgeräusche, dann das Klavier.", shared: false),
            Self.aufnahme("s-general", .meeting, Self.ms(daysAgo: 1, 15, 12), 1_927_000, "Generalprobe",
                          "Der Einlass beginnt eine halbe Stunde früher.", shared: true),
        ]
    }

    func schwarmDetail(_ id: String) -> RecordingDetail? {
        guard let s = schwarmAufnahmen.first(where: { $0.id == id }) else { return nil }
        let saetze = id == "s-licht"
            ? ["Die kleine Bühne steht jetzt am Fenster. Das Licht fällt von der Seite auf den Vorhang. So kommt die Struktur vom Stoff viel besser raus.",
               "Morgen noch einmal kurz vor Sonnenuntergang testen. Die zweite Lampe lassen wir diesmal aus."]
            : [s.excerpt ?? ""]
        let je = s.durationMs / UInt64(saetze.count)
        let segmente = saetze.enumerated().map { i, t in
            SegmentView(startMs: UInt64(i) * je, endMs: UInt64(i + 1) * je, text: t, speaker: nil, speakerName: nil)
        }
        let text = TranscriptView(id: "t-\(id)", model: "whisper turbo q8", preview: false, language: "de",
                                  text: saetze.joined(separator: " "), segments: segmente, place: "Atelier")
        return RecordingDetail(summary: s, source: "ios", language: "de", notes: nil, noteConflicts: [], transcript: text,
                               transcripts: [text], latestSummary: nil, markers: [], tracks: [], speakerNames: [:],
                               keepAudio: false)
    }
}
#endif
