import Foundation

/// Stage of a queue item, mirroring the core's `QueueStage`.
public enum StageKey: String, Sendable, CaseIterable, Comparable {
    case recorded
    case uploading
    case waiting
    case transcribing
    case transcribed
    case summarized
    case failed
    case cancelled

    public var title: String {
        switch self {
        case .recorded: "Aufgenommen"
        case .uploading: "Wird hochgeladen"
        case .waiting: "Wartet am PC"
        case .transcribing: "Transkribiert …"
        case .transcribed: "Fertig"
        case .summarized: "Zusammengefasst"
        case .failed: "Fehlgeschlagen"
        case .cancelled: "Abgebrochen"
        }
    }

    public var systemImage: String {
        switch self {
        case .recorded: "mic.circle"
        case .uploading: "arrow.up.circle"
        case .waiting: "hourglass.circle"
        case .transcribing: "waveform.circle"
        case .transcribed: "text.bubble"
        case .summarized: "checklist"
        case .failed: "exclamationmark.triangle"
        case .cancelled: "xmark.circle"
        }
    }

    /// Still moving (or able to move) through the pipeline.
    public var isOpen: Bool {
        switch self {
        case .recorded, .uploading, .waiting, .transcribing: true
        default: false
        }
    }

    /// The steps the progress row shows, in order.
    public static let steps: [StageKey] = [.recorded, .uploading, .waiting, .transcribing, .transcribed, .summarized]

    /// How far along the steps an item is (0-based), `nil` for failed or cancelled.
    public var stepIndex: Int? { Self.steps.firstIndex(of: self) }

    private var order: Int { Self.allCases.firstIndex(of: self)! }
    public static func < (a: StageKey, b: StageKey) -> Bool { a.order < b.order }
}

/// Why an item waits, mirroring the core's `BlockReason`, with the text
/// the queue shows and what the user can do about it.
public enum BlockKey: String, Sendable, CaseIterable {
    case notPaired
    case noNetwork
    case waitingForWifi
    case cellularLimit
    case lowPowerMode
    case nodeOffline
    case nodeBusy
    case tokenInvalid
    case fingerprintMismatch
    case wrongNode
    case relayUnreachable
    case foregroundOnly

    public var title: String {
        switch self {
        case .notPaired: "Kein PC gekoppelt"
        case .noNetwork: "Kein Netz"
        case .waitingForWifi: "Wartet auf WLAN"
        case .cellularLimit: "Zu groß für Mobilfunk"
        case .lowPowerMode: "Stromsparmodus"
        case .nodeOffline: "PC nicht erreichbar"
        case .nodeBusy: "PC beschäftigt"
        case .tokenInvalid: "Kopplung ungültig"
        case .fingerprintMismatch: "Falsches Zertifikat"
        case .wrongNode: "Anderer PC antwortet"
        case .relayUnreachable: "Relay nicht erreichbar"
        case .foregroundOnly: "Nur bei offener App"
        }
    }

    /// A short way out, for an error message (toast, radio microphone).
    /// The queue and "stand." show the state word and the fix's button instead.
    public var hint: String {
        switch self {
        case .notPaired: "PC per QR-Code koppeln."
        case .noNetwork: "Geht mit Netz weiter."
        case .waitingForWifi: "Geht im WLAN weiter."
        case .cellularLimit: "Geht im WLAN weiter."
        case .lowPowerMode: "Geht ohne Stromsparmodus weiter."
        case .nodeOffline: "PC einschalten oder VPN verbinden."
        case .nodeBusy: "Geht weiter, sobald der PC frei ist."
        case .tokenInvalid: "Neu koppeln."
        case .fingerprintMismatch: "Nichts gesendet. Neu koppeln."
        case .wrongNode: "Neu koppeln."
        case .relayUnreachable: "Relay in Einstellungen › erweitert prüfen."
        case .foregroundOnly: "Brücke einschalten oder App offen lassen."
        }
    }

    /// The one thing the user can do about it, shown as a button.
    public var fix: BlockFix? {
        switch self {
        case .notPaired, .tokenInvalid, .fingerprintMismatch, .wrongNode: .pair
        case .waitingForWifi, .cellularLimit, .lowPowerMode: .urgent
        case .relayUnreachable: .relaySettings
        case .foregroundOnly: .bridgeOn
        case .noNetwork, .nodeBusy, .nodeOffline: nil
        }
    }

    public var systemImage: String {
        switch self {
        case .notPaired: "qrcode.viewfinder"
        case .noNetwork: "wifi.slash"
        case .waitingForWifi: "wifi"
        case .cellularLimit: "antenna.radiowaves.left.and.right.slash"
        case .lowPowerMode: "battery.25"
        case .nodeOffline: "desktopcomputer.trianglebadge.exclamationmark"
        case .nodeBusy: "hourglass"
        case .tokenInvalid, .fingerprintMismatch, .wrongNode: "lock.trianglebadge.exclamationmark"
        case .relayUnreachable: "point.3.connected.trianglepath.dotted"
        case .foregroundOnly: "iphone"
        }
    }

    /// Whether the fix is to pair again.
    public var needsPairing: Bool { fix == .pair }
}

/// What a button next to a waiting item does.
public enum BlockFix: Sendable, Equatable {
    /// Pair (again) with the QR code.
    case pair
    /// Mark the item urgent: it overrides the upload rules.
    case urgent
    /// Open Einstellungen › erweitert (relay).
    case relaySettings
    /// Switch the bridge on (or, where that is not possible, send now
    /// while the app is open).
    case bridgeOn
}

/// The words of a queue item's state, as the queue row and "stand." show
/// them: one state per item, its real one. A position at the PC only for
/// an item the PC holds and reported a place for. A busy PC is said with
/// the place; the other reasons replace the stage's words, except the
/// upload rules for an upload already running (it goes on regardless).
/// An item at the PC on an iroh-only way says just "am pc": nothing polls
/// it while the app is closed, so a place or "in arbeit" may be old.
public enum QueueWords {
    public static func word(stage: StageKey, blocked: BlockKey?, position: UInt32?, busy: Bool = false) -> String {
        switch stage {
        case .recorded:
            return blocked?.title.lowercased() ?? "bereit zum senden"
        case .uploading:
            if let b = blocked, !b.isUploadRule { return b.title.lowercased() }
            return "lädt hoch"
        case .waiting where blocked == .foregroundOnly, .transcribing where blocked == .foregroundOnly:
            return "am pc"
        case .waiting:
            if let b = blocked, b != .nodeBusy { return b.title.lowercased() }
            let platz = position.map { $0 == 0 ? "als nächstes dran" : "platz \($0 + 1)" }
            if blocked == .nodeBusy || busy {
                return ["pc beschäftigt", platz].compactMap { $0 }.joined(separator: " · ")
            }
            guard let p = position else { return "am pc" }
            return p == 0 ? "als nächstes dran" : "am pc · platz \(p + 1)"
        case .transcribing:
            if let b = blocked, b != .nodeBusy { return b.title.lowercased() }
            return "transkribiert …"
        case .transcribed, .summarized, .failed, .cancelled:
            return stage.title.lowercased()
        }
    }

    /// The next try of an item waiting on a backoff: "versuch 3 · 14:32",
    /// "versuch 3 · fällig" once the time passed. `attempts` counts the
    /// failed tries; a try refused as busy counts as one too.
    public static func retry(attempts: UInt32, at: Date, now: Date = Date(),
                             calendar: Calendar = .current) -> String {
        let nummer = max(attempts + 1, 2)
        guard at > now else { return "versuch \(nummer) · fällig" }
        let f = DateFormatter()
        f.calendar = calendar
        f.timeZone = calendar.timeZone
        f.locale = Locale(identifier: "de_DE")
        f.dateFormat = calendar.isDate(at, inSameDayAs: now) ? "HH:mm" : "d.M. HH:mm"
        return "versuch \(nummer) · \(f.string(from: at))"
    }
}

extension BlockKey {
    /// Wi-Fi only, the cellular limit, Low Power Mode: they hold back a
    /// start, not a running upload.
    public var isUploadRule: Bool {
        self == .waitingForWifi || self == .cellularLimit || self == .lowPowerMode
    }
}

/// One way the last route check tried and why it failed, from the core's
/// `lan https://192.0.2.20:7473: timeout (detail)`.
public struct TriedWay: Equatable, Sendable {
    /// "heimnetz", "adresse", "iroh"; empty when the text had no way.
    public var way: String
    public var route: String
    /// The reason in the app's words; empty when unknown.
    public var reason: String
    /// The cause's own words (an OS error), if any.
    public var detail: String?

    public init(way: String, route: String, reason: String, detail: String?) {
        self.way = way
        self.route = route
        self.reason = reason
        self.detail = detail
    }

    public init(_ text: String) {
        var rest = Substring(text)
        way = ""
        if let space = rest.firstIndex(of: " ") {
            switch rest[..<space] {
            case "lan": way = "heimnetz"
            case "url": way = "adresse"
            case "iroh": way = "iroh"
            default: break
            }
            if !way.isEmpty { rest = rest[rest.index(after: space)...] }
        }
        guard let colon = rest.range(of: ": ") else {
            route = String(rest)
            reason = ""
            detail = nil
            return
        }
        route = String(rest[..<colon.lowerBound])
        var tail = String(rest[colon.upperBound...])
        detail = nil
        if let open = tail.firstIndex(of: "("), tail.hasSuffix(")") {
            let inner = tail[tail.index(after: open)..<tail.index(before: tail.endIndex)]
            detail = inner.isEmpty ? nil : String(inner)
            tail = String(tail[..<open]).trimmingCharacters(in: .whitespaces)
        }
        reason = Self.reasons[tail] ?? tail.lowercased()
    }

    static let reasons: [String: String] = [
        "config": "nicht nutzbar",
        "no_route": "kein weg dorthin",
        "unreachable": "keine verbindung",
        "timeout": "keine antwort",
        "pin_mismatch": "falsches zertifikat",
        "token_invalid": "kopplung ungültig",
        "wrong_node": "anderer pc",
        "busy": "beschäftigt",
        "protocol": "kein nurvoice",
    ]
}
