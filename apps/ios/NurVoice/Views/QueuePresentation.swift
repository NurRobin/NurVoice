import NurVoiceDesign
import NurVoiceKit
import SwiftUI

/// How one queue item looks wherever its recording appears (collection
/// row, "stand."): LED or band, the reason in words, and the one fix.
struct Weg {
    enum Loesung {
        case senden, koppeln, neuKoppeln, erneut, eilig, bruecke, relay, abholen, jetzt, rueckgaengig

        var titel: String {
            switch self {
            case .senden: "jetzt senden"
            case .koppeln: "pc koppeln"
            case .neuKoppeln: "neu koppeln"
            case .erneut: "erneut versuchen"
            case .eilig: "trotzdem senden"
            case .bruecke: "brücke einschalten"
            case .relay: "relay einstellen"
            case .abholen: "aktualisieren"
            case .jetzt: "jetzt versuchen"
            case .rueckgaengig: "rückgängig"
            }
        }

        /// The title in a menu: a capital at the start only ("Erneut
        /// versuchen", not "Erneut Versuchen"), "PC" in capitals.
        var menueTitel: String {
            let t = titel.replacingOccurrences(of: "pc ", with: "PC ")
            return t.prefix(1).uppercased() + t.dropFirst()
        }
    }

    var led: Led.Farbe
    var verhalten: Led.Verhalten = .steht
    /// The state in words, lowercase (shown in capitals).
    var wort: String
    /// Strokes of the band done; `nil` hides the band.
    var fertig: Int?
    var jetzt: Int?
    var lauflicht = false
    /// Upload or recognition progress, 0…100.
    var prozent: Int?
    var loesung: Loesung?
    /// Why it failed, as the node or the network said it (failed items only).
    var hinweis: String?
    /// When the next try of an item waiting on a backoff starts.
    var wiederholung: Date?

    /// `brueckeSchaltbar`: the bridge is off but would work for the active
    /// PC (it has a bridge key, a Connect server is known). `offline`: the
    /// phone has no network, so nothing can go now. `pcBeschaeftigt`: the
    /// active PC said it is busy.
    init(_ item: QueueItem, brueckeSchaltbar: Bool = false, offline: Bool = false, pcBeschaeftigt: Bool = false) {
        let block = item.blocked?.key
        wort = QueueWords.word(stage: item.stage.key, blocked: block, position: item.position,
                               busy: pcBeschaeftigt)
        switch item.stage {
        case .recorded:
            led = .gelb
            fertig = 1
            jetzt = block == nil ? 1 : nil
        case .uploading:
            led = .signal
            fertig = 1
            jetzt = 1
            if item.size > 0 { prozent = Int(Double(item.sent) / Double(item.size) * 100) }
        case .waiting:
            led = .gelb
            fertig = 2
            jetzt = 2
        case .transcribing:
            led = .gelb
            fertig = 3
            jetzt = 3
            lauflicht = true
            prozent = item.progress.map { Int($0 * 100) }
        case .transcribed, .summarized:
            led = .gruen
            fertig = 4
        case .failed:
            led = .signal
            verhalten = .blinkt
            hinweis = item.detail
            loesung = .erneut
        case .cancelled:
            led = .aus
            loesung = .rueckgaengig
        }
        if let block {
            switch block.fix {
            case .pair:
                led = .signal
                verhalten = .blinkt
                loesung = block == .notPaired ? .koppeln : .neuKoppeln
            case .urgent:
                loesung = item.urgent ? nil : .eilig
            case .relaySettings:
                loesung = .relay
            case .bridgeOn:
                // not sent yet: the bridge would carry it, or send it now
                // while the app is open; at the PC already: fetch its state
                // now (a result of a direct upload never comes by the bridge)
                if item.stage == .recorded {
                    loesung = brueckeSchaltbar ? .bruecke : .senden
                } else if item.stage != .uploading {
                    loesung = .abholen
                }
            case nil:
                break
            }
        }
        if loesung == nil, item.stage == .recorded {
            loesung = .senden
        }
        if item.stage.key.isOpen, let at = item.retryAtMs {
            wiederholung = Date(timeIntervalSince1970: Double(at) / 1000)
            // a try on a backoff: start it now rather than wait
            if block?.needsPairing != true, loesung == nil || loesung == .senden {
                loesung = .jetzt
            }
        }
        if offline || block == .noNetwork, [.senden, .jetzt, .abholen].contains(loesung) {
            loesung = nil
        }
    }

    /// The fix as its own menu entry: not when the menu has it anyway, as
    /// "Erneut versuchen" (retry) or "Eilig" (urgent).
    static func eigeneLoesung(_ l: Weg.Loesung?) -> Weg.Loesung? {
        l == .erneut || l == .jetzt || l == .eilig ? nil : l
    }

    /// "Senden abbrechen" while the audio is still on its way; once the PC
    /// has it, cancelling stops its transcription there. A job that went
    /// over the Connect bridge cannot be stopped from here: the phone only
    /// stops waiting for it.
    static func abbrechenTitel(_ item: QueueItem) -> String {
        if item.stage == .recorded || item.stage == .uploading { return "Senden abbrechen" }
        return item.via == .bridge ? "Nicht mehr warten" : "Transkription abbrechen"
    }

    /// "Erneut" in the menus: a failed item, a blocked one, one on a backoff.
    static func erneutMoeglich(_ item: QueueItem) -> Bool {
        item.stage == .failed || item.blocked != nil || (item.stage.key.isOpen && item.retryAtMs != nil)
    }
}

extension AppModel {
    /// The open (or failed) queue item of a recording, if it is on its way.
    func wegItem(for recording: String) -> QueueItem? {
        queue.first { $0.recording == recording && ($0.stage.key.isOpen || $0.stage == .failed || $0.id == abgebrochen) }
    }

    /// The settings tab's badge: missing permissions only. Waiting items,
    /// conflicts and an invalid pairing show where they happen.
    var needsAttention: Int {
        erlaubnisse.fehlend
    }

    /// Runs the fix a queue item offers.
    func loese(_ loesung: Weg.Loesung, _ item: QueueItem) {
        switch loesung {
        case .senden: Task { await uploadNow(item) }
        case .koppeln, .neuKoppeln: showPairing = true
        case .erneut: retry(item)
        case .eilig: setUrgent(item, true)
        case .bruecke: settings.bridgeEnabled = true
        case .relay:
            tab = .settings
            settingsPath = [.seite(.erweitert)]
        case .abholen: Task { await refreshJobs() }
        case .jetzt: retry(item)
        case .rueckgaengig: rueckgaengig(item)
        }
    }

    /// The bridge is off but would carry uploads for the active PC.
    var brueckeSchaltbar: Bool {
        !settings.bridgeEnabled && settings.effectiveConnectURL != nil
            && (nodes.first(where: \.active)?.bridge ?? false)
    }

    /// The queue item's look with this app's state.
    func weg(_ item: QueueItem) -> Weg {
        Weg(item, brueckeSchaltbar: brueckeSchaltbar, offline: offline, pcBeschaeftigt: route?.busy == true)
    }

    /// The phone has no network at all.
    var offline: Bool {
        #if DEBUG
        if SampleData.active != nil { return SampleData.active == .offline }
        #endif
        return network.conditions.network == .none
    }
}

/// The status line of a recording on its way: band or LED, the reason,
/// and the fix as a text button.
struct WegStatus: View {
    @Environment(AppModel.self) private var model
    let item: QueueItem
    /// Said before the state, e.g. "vorab vom iphone".
    var vorsatz: String?

    var body: some View {
        let w = model.weg(item)
        Statuszeile {
            if let v = vorsatz { Beschriftung(v) }
            if let f = w.fertig, item.stage != .recorded || item.blocked == nil {
                Band(fertig: f, jetzt: w.jetzt)
                if w.lauflicht { Lauflicht() }
                Beschriftung(w.wort, farbe: T.ink)
            } else {
                Zustand(w.led, w.wort, verhalten: w.verhalten)
            }
        } loesung: {
            if let l = w.loesung {
                HStack(spacing: 14) {
                    if let at = w.wiederholung { Wiederholung(attempts: item.attempts, at: at) }
                    Button(l.titel) { model.loese(l, item) }
                        .buttonStyle(.textknopf)
                }
            } else if let at = w.wiederholung {
                Wiederholung(attempts: item.attempts, at: at)
            } else if let p = w.prozent {
                HStack(alignment: .firstTextBaseline, spacing: 3) {
                    Anzeige("\(p)", .s)
                    Text("%").nvStil(.fein).foregroundStyle(T.muted)
                }
                .accessibilityElement(children: .combine)
                .accessibilityLabel("\(p) Prozent")
            }
        }
    }
}

/// "versuch 3 · 14:32", turning into "versuch 3 · fällig" when the time
/// comes (the view redraws then; nothing in the model ticks).
struct Wiederholung: View {
    let attempts: UInt32
    let at: Date

    var body: some View {
        TimelineView(.explicit([at])) { _ in
            Beschriftung(QueueWords.retry(attempts: attempts, at: at, now: Date()))
                .lineLimit(1)
                .fixedSize()
        }
    }
}
