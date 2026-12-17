import NurVoiceDesign
import NurVoiceKit
import SwiftUI

/// How one queue item looks wherever its recording appears (collection
/// row, "stand."): LED or band, the reason in words, and the one fix.
struct Weg {
    enum Loesung {
        case senden, koppeln, neuKoppeln, erneut, eilig, bruecke, relay, abholen, jetzt, rueckgaengig, zusage
        /// Opens the purchase: the cloud waits for a subscription.
        case kaufen
        /// Asks whether the processor the approval names is agreed to.
        case zustimmen

        var titel: String {
            switch self {
            case .senden: String(localized: "send now")
            case .koppeln: String(localized: "pair pc")
            case .neuKoppeln: String(localized: "pair again")
            case .erneut: String(localized: "try again")
            case .eilig: String(localized: "send anyway")
            case .bruecke: String(localized: "turn on bridge")
            case .relay: String(localized: "set up relay")
            case .abholen: String(localized: "refresh")
            case .jetzt: String(localized: "try now")
            case .rueckgaengig: String(localized: "undo")
            case .zusage: String(localized: "try again")
            case .kaufen: String(localized: "cloud")
            case .zustimmen: String(localized: "review")
            }
        }

        /// The title in a menu: a capital at the start only ("Try again",
        /// not "Try Again"), "PC" in capitals.
        var menueTitel: String {
            let t = titel.split(separator: " ").map { $0 == "pc" ? "PC" : String($0) }.joined(separator: " ")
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
    init(_ item: QueueItem, brueckeSchaltbar: Bool = false, offline: Bool = false, pcBeschaeftigt: Bool = false,
         kaufbar: Bool = false) {
        var gesperrt = item.blocked?.key
        // what the cloud said decides; a wait that lasts into tomorrow, with
        // no reason given, is the daily limit
        if gesperrt == .cloudWaiting {
            gesperrt = CloudWords.waitBlock(item.waitReason?.key, detail: item.detail, retryAtMs: item.retryAtMs)
        }
        let block = gesperrt
        wort = QueueWords.word(stage: item.stage.key, blocked: block, position: item.position,
                               busy: pcBeschaeftigt, atCloud: item.origin == CloudWords.origin)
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
            hinweis = item.detail.map(Self.detailText)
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
            case .cloudGrant:
                led = .gelb
                loesung = .zusage
            case .cloudConsent:
                led = .gelb
                loesung = .zustimmen
            case nil:
                break
            }
            if block == .cloudRefused { led = .signal }
        }
        let cloudWartet = block == .cloudWaiting || block == .cloudDailyLimit
        if loesung == nil, item.stage == .recorded {
            loesung = .senden
        }
        // a cloud that asked to wait is no failed try: the word says it
        if item.stage.key.isOpen, !cloudWartet, let at = item.retryAtMs {
            wiederholung = Date(timeIntervalSince1970: Double(at) / 1000)
            // a try on a backoff: start it now rather than wait
            if block?.needsPairing != true, loesung == nil || loesung == .senden {
                loesung = .jetzt
            }
        }
        if block == .cloudDailyLimit, loesung == .senden { loesung = nil }
        // the sample or the month is used up: the key that opens the purchase
        if cloudWartet, CloudWords.offersPurchase(item.waitReason?.key, canBuy: kaufbar) { loesung = .kaufen }
        if offline || block == .noNetwork, [.senden, .jetzt, .abholen].contains(loesung) {
            loesung = nil
        }
    }

    /// The core's own fixed detail texts in the app's words; anything else
    /// (the node's or the network's message) as it came.
    static func detailText(_ detail: String) -> String {
        switch detail {
        case "the audio is no longer on this device": String(localized: "the audio is no longer on this device.")
        case "the node no longer knows the job": String(localized: "the pc no longer knows this recording.")
        case "the result could not be read": String(localized: "the result could not be read.")
        default: detail
        }
    }

    /// The fix as its own menu entry: not when the menu has it anyway, as
    /// "Try again" (retry) or "Urgent".
    static func eigeneLoesung(_ l: Weg.Loesung?) -> Weg.Loesung? {
        l == .erneut || l == .jetzt || l == .eilig || l == .zusage || l == .zustimmen ? nil : l
    }

    /// "Cancel sending" while the audio is still on its way; once the PC
    /// has it, cancelling stops its transcription there. A job that went
    /// over the Connect bridge cannot be stopped from here: the phone only
    /// stops waiting for it.
    static func abbrechenTitel(_ item: QueueItem) -> String {
        if item.stage == .recorded || item.stage == .uploading { return String(localized: "Cancel sending") }
        return item.via == .bridge ? String(localized: "Stop waiting") : String(localized: "Cancel transcription")
    }

    /// "Retry" in the menus: a failed item, a blocked one, one on a backoff.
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
        case .zusage: retryCloudGrant()
        case .kaufen: showPurchase = true
        case .zustimmen: consentFrage = cloud.processor
        }
    }

    /// The bridge is off but would carry uploads for the active PC.
    var brueckeSchaltbar: Bool {
        !settings.bridgeEnabled && settings.effectiveConnectURL != nil
            && (nodes.first(where: \.active)?.bridge ?? false)
    }

    /// The queue item's look with this app's state.
    func weg(_ item: QueueItem) -> Weg {
        Weg(item, brueckeSchaltbar: brueckeSchaltbar, offline: offline, pcBeschaeftigt: route?.busy == true,
            kaufbar: kaufMoeglich)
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
    /// Said before the state, e.g. "preview from the iphone".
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
                    Text(verbatim: "%").nvStil(.fein).foregroundStyle(T.muted)
                }
                .accessibilityElement(children: .combine)
                .accessibilityLabel("\(p) percent")
            }
        }
    }
}

/// "try 3 · 14:32", turning into "try 3 · due" when the time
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
