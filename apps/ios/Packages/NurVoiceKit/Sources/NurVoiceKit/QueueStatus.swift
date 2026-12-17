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
        case .recorded: tr("Recorded")
        case .uploading: tr("Uploading")
        case .waiting: tr("Waiting at the PC")
        case .transcribing: tr("Transcribing …")
        case .transcribed: tr("Done")
        case .summarized: tr("Summarized")
        case .failed: tr("Failed")
        case .cancelled: tr("Cancelled")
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
    /// The cloud is on, but the phone holds no usable approval yet.
    case cloudNeedsGrant
    /// The cloud asked the job to wait.
    case cloudWaiting
    /// The cloud's daily limit: a `cloudWaiting` that lasts until tomorrow
    /// (never mapped from the core directly, see `CloudWords.isDailyLimit`).
    case cloudDailyLimit
    /// The cloud blocked this allowance.
    case cloudRefused
    /// The approval names a processor the user has not agreed to yet.
    case cloudNeedsConsent

    public var title: String {
        switch self {
        case .notPaired: tr("No PC paired")
        case .noNetwork: tr("No network")
        case .waitingForWifi: tr("Waiting for Wi-Fi")
        case .cellularLimit: tr("Too large for cellular")
        case .lowPowerMode: tr("Low Power Mode")
        case .nodeOffline: tr("PC not reachable")
        case .nodeBusy: tr("PC busy")
        case .tokenInvalid: tr("Pairing invalid")
        case .fingerprintMismatch: tr("Wrong certificate")
        case .wrongNode: tr("Another PC answers")
        case .relayUnreachable: tr("Relay not reachable")
        case .foregroundOnly: tr("Only with the app open")
        case .cloudNeedsGrant: tr("Cloud not ready")
        case .cloudWaiting: tr("Waiting")
        case .cloudDailyLimit: tr("Limit, runs tomorrow")
        case .cloudRefused: tr("Cloud blocked")
        case .cloudNeedsConsent: tr("Needs consent")
        }
    }

    /// A short way out, for an error message (toast, radio microphone).
    /// The queue and "status." show the state word and the fix's button instead.
    public var hint: String {
        switch self {
        case .notPaired: tr("Pair a PC with the QR code.")
        case .noNetwork: tr("Continues with a network.")
        case .waitingForWifi: tr("Continues on Wi-Fi.")
        case .cellularLimit: tr("Continues on Wi-Fi.")
        case .lowPowerMode: tr("Continues without Low Power Mode.")
        case .nodeOffline: tr("Turn on the PC or connect the VPN.")
        case .nodeBusy: tr("Continues as soon as the PC is free.")
        case .tokenInvalid: tr("Pair again.")
        case .fingerprintMismatch: tr("Nothing sent. Pair again.")
        case .wrongNode: tr("Pair again.")
        case .relayUnreachable: tr("Check the relay in Settings › advanced.")
        case .foregroundOnly: tr("Turn on the bridge or keep the app open.")
        case .cloudNeedsGrant: tr("Continues as soon as the cloud is set up.")
        case .cloudWaiting: tr("Continues by itself.")
        case .cloudDailyLimit: tr("Continues tomorrow.")
        case .cloudRefused: tr("The cloud is blocked for this iPhone.")
        case .cloudNeedsConsent: tr("Agree to the processor to continue.")
        }
    }

    /// The one thing the user can do about it, shown as a button.
    public var fix: BlockFix? {
        switch self {
        case .notPaired, .tokenInvalid, .fingerprintMismatch, .wrongNode: .pair
        case .waitingForWifi, .cellularLimit, .lowPowerMode: .urgent
        case .relayUnreachable: .relaySettings
        case .foregroundOnly: .bridgeOn
        case .cloudNeedsGrant: .cloudGrant
        case .cloudNeedsConsent: .cloudConsent
        case .noNetwork, .nodeBusy, .nodeOffline, .cloudWaiting, .cloudDailyLimit, .cloudRefused: nil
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
        case .cloudNeedsGrant, .cloudWaiting, .cloudDailyLimit, .cloudNeedsConsent: "cloud"
        case .cloudRefused: "cloud.bolt"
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
    /// Ask the cloud's gate for an approval again.
    case cloudGrant
    /// Ask whether the new processor is agreed to.
    case cloudConsent
}

/// The words of a queue item's state, as the queue row and "status." show
/// them: one state per item, its real one. A position at the PC only for
/// an item the PC holds and reported a place for. A busy PC is said with
/// the place; the other reasons replace the stage's words, except the
/// upload rules for an upload already running (it goes on regardless).
/// An item at the cloud says "at the cloud" and no place.
/// An item at the PC on an iroh-only way says just "at the pc": nothing polls
/// it while the app is closed, so a place may be old.
public enum QueueWords {
    public static func word(stage: StageKey, blocked: BlockKey?, position: UInt32?, busy: Bool = false,
                            atCloud: Bool = false) -> String {
        switch stage {
        case .recorded:
            return blocked?.title.lowercased() ?? tr("ready to send")
        case .uploading:
            if let b = blocked, !b.isUploadRule { return b.title.lowercased() }
            return tr("uploading")
        case .waiting where blocked == .foregroundOnly, .transcribing where blocked == .foregroundOnly:
            return tr("at the pc")
        case .waiting where atCloud && blocked == nil:
            // the cloud has no queue the phone could read a place from
            return tr("at the cloud")
        case .waiting:
            if let b = blocked, b != .nodeBusy { return b.title.lowercased() }
            let platz = position.map { $0 == 0 ? tr("next in line") : tr("place %lld", Int($0) + 1) }
            if blocked == .nodeBusy || busy {
                return [tr("pc busy"), platz].compactMap { $0 }.joined(separator: " · ")
            }
            guard let p = position else { return tr("at the pc") }
            return p == 0 ? tr("next in line") : tr("at the pc · place %lld", Int(p) + 1)
        case .transcribing:
            if let b = blocked, b != .nodeBusy { return b.title.lowercased() }
            return tr("transcribing …")
        case .transcribed, .summarized, .failed, .cancelled:
            return stage.title.lowercased()
        }
    }

    /// The next try of an item waiting on a backoff: "try 3 · 14:32",
    /// "try 3 · due" once the time passed. `attempts` counts the
    /// failed tries; a try refused as busy counts as one too.
    public static func retry(attempts: UInt32, at: Date, now: Date = Date(),
                             calendar: Calendar = .current, locale: Locale = .current,
                             clock: ClockStyle = Clock.style) -> String {
        let nummer = Int(max(attempts + 1, 2))
        guard at > now else { return tr("try %lld · due", nummer) }
        let time = Clock.time(at, style: clock, locale: locale, calendar: calendar)
        let when = calendar.isDate(at, inSameDayAs: now) ? time : Clock.date(at, "dM", locale: locale, calendar: calendar) + " " + time
        return tr("try %lld · %@", nummer, when)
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
    /// "home network", "address", "iroh" (localized); empty when the text had no way.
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
            case "lan": way = tr("home network")
            case "url": way = tr("address")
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

    static var reasons: [String: String] { [
        "config": tr("not usable"),
        "no_route": tr("no way there"),
        "unreachable": tr("no connection"),
        "timeout": tr("no answer"),
        "pin_mismatch": tr("wrong certificate"),
        "token_invalid": tr("pairing invalid"),
        "wrong_node": tr("another pc"),
        "busy": tr("busy"),
        "protocol": tr("not nurvoice"),
    ] }
}
