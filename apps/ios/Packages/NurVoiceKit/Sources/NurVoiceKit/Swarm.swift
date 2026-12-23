import Foundation

/// One of the user's own devices as the devices page shows it, mirroring the
/// core's `SwarmDevice` (the bindings are not part of this package). `nil`
/// is always "not known", never a permission.
public struct SwarmMember: Equatable, Identifiable, Sendable {
    /// How long after its last contact a device counts as there (the core's
    /// `RECENT_MS`).
    public static let recent: TimeInterval = 120

    public var id: String
    public var name: String
    /// This phone or pad.
    public var local: Bool
    public var kind: String?
    public var profile: String?
    public var tasks: [String]
    public var reachable: Bool?
    public var lastSeenMs: UInt64?
    /// Whether what it makes from now on is shared.
    public var shareNew: Bool?
    /// Whether it receives what others share.
    public var receive: Bool?
    /// A change is accepted here but not yet confirmed by every device.
    public var sharePending: Bool
    public var receivePending: Bool
    public var editable: Bool

    public init(id: String, name: String, local: Bool = false, kind: String? = nil, profile: String? = nil,
                tasks: [String] = [], reachable: Bool? = nil, lastSeenMs: UInt64? = nil, shareNew: Bool? = nil,
                receive: Bool? = nil, sharePending: Bool = false, receivePending: Bool = false, editable: Bool = false) {
        self.id = id
        self.name = name
        self.local = local
        self.kind = kind
        self.profile = profile
        self.tasks = tasks
        self.reachable = reachable
        self.lastSeenMs = lastSeenMs
        self.shareNew = shareNew
        self.receive = receive
        self.sharePending = sharePending
        self.receivePending = receivePending
        self.editable = editable
    }

    // MARK: what it is

    public enum Kind: Equatable, Sendable { case pc, laptop, iphone, ipad, server, other }

    /// The kind it names itself. Of the profiles only the servers' leave no doubt.
    public var shape: Kind {
        switch kind {
        case "pc": .pc
        case "laptop": .laptop
        case "iphone": .iphone
        case "ipad": .ipad
        case "server": .server
        default:
            switch profile {
            case "gateway", "gpu", "home": .server
            default: .other
            }
        }
    }

    /// A machine without a user interface: it has a role and no settings here.
    public var isServer: Bool { shape == .server }

    public var kindWord: String {
        switch shape {
        case .pc: "PC"
        case .laptop: "Laptop"
        case .iphone: "iPhone"
        case .ipad: "iPad"
        case .server: tr("Server")
        case .other: tr("device")
        }
    }

    /// What it does, in a fixed order. Tasks this version does not know are
    /// left out.
    public var taskWords: [String] {
        [("record", tr("records")), ("compute", tr("transcribes")),
         ("compute.external", tr("transcribes through a service")), ("router", tr("routes jobs")),
         ("cache", tr("stores temporarily")), ("collection", tr("stores recordings"))]
            .filter { tasks.contains($0.0) }
            .map(\.1)
    }

    /// "iPhone · records": what sets it apart in the list. Every device with
    /// a user interface stores recordings, so there only its own page says it.
    public var summary: String {
        let words = isServer || tasks.count < 2 ? taskWords : taskWords.filter { $0 != tr("stores recordings") }
        return ([kindWord] + words).joined(separator: " · ")
    }

    // MARK: whether it is there

    public enum Presence: Equatable, Sendable {
        case online
        case last(Date)
        case unknown
    }

    public var presence: Presence {
        if reachable == true { return .online }
        guard let ms = lastSeenMs else { return .unknown }
        return .last(Date(timeIntervalSince1970: Double(ms) / 1000))
    }

    /// When "online" is no longer certain without another contact.
    public var onlineUntil: Date? {
        guard !local, reachable == true, let ms = lastSeenMs else { return nil }
        return Date(timeIntervalSince1970: Double(ms) / 1000 + Self.recent)
    }

    // MARK: the two rules

    public enum Rule: Equatable, Hashable, Sendable { case shareNew, receive }

    public func value(_ rule: Rule) -> Bool? { rule == .shareNew ? shareNew : receive }

    public func pending(_ rule: Rule) -> Bool { rule == .shareNew ? sharePending : receivePending }

    /// Any own device may restrict; only the device itself opens up again.
    /// The core decides, this is what the switch offers.
    public func canChange(_ rule: Rule) -> Bool {
        guard editable, !isServer, let now = value(rule) else { return false }
        return local || now
    }

    /// It is restricted and only the device itself can change that.
    public func locked(_ rule: Rule) -> Bool { !local && !isServer && value(rule) == false }

    /// What the overview says about a rule: "shares new", "receives nothing".
    public func word(_ rule: Rule) -> String? {
        switch (rule, value(rule)) {
        case (_, nil): nil
        case (.shareNew, true?): tr("shares new")
        case (.shareNew, false?): tr("new stays local")
        case (.receive, true?): tr("receives")
        case (.receive, false?): tr("receives nothing")
        }
    }
}

public enum SwarmSyncTrouble {
    /// Whether a failed exchange belongs on top of the page: a device answered
    /// and it still failed, or nobody could be reached. One device that is
    /// switched off is everyday and only named beside the last exchange.
    public static func onTop(reasons: [String], anyOtherOnline: Bool) -> Bool {
        reasons.contains { $0 != "unreachable" } || !reasons.isEmpty && !anyOtherOnline
    }
}

public enum SwarmTime {
    /// "today, 08:15", "yesterday, 21:40", "Aug 12", "Aug 12, 2025".
    public static func text(_ d: Date, now: Date = Date(), style: ClockStyle = Clock.style, locale: Locale = .current,
                            calendar: Calendar = .current) -> String {
        let time = Clock.time(d, style: style, locale: locale, calendar: calendar)
        if calendar.isDate(d, inSameDayAs: now) { return tr("today, %@", time) }
        if let y = calendar.date(byAdding: .day, value: -1, to: now), calendar.isDate(d, inSameDayAs: y) {
            return tr("yesterday, %@", time)
        }
        let thisYear = calendar.isDate(d, equalTo: now, toGranularity: .year)
        return Clock.date(d, thisYear ? "dMMM" : "dMMMy", locale: locale, calendar: calendar)
    }

    public static func text(ms: UInt64, now: Date = Date()) -> String {
        text(Date(timeIntervalSince1970: Double(ms) / 1000), now: now)
    }
}

/// Where a recording is, for the small sign in the list and the row in its
/// detail. `nil` (see `init`) while the core does not say.
public enum ShareMark: Equatable, Sendable {
    /// Made here and only here.
    case local
    /// Made here, the other devices get it.
    case shared
    /// Made by another device, which alone decides about it.
    case received(from: String?)

    public init?(shared: Bool?, madeHere: Bool, originName: String?) {
        guard let shared else { return nil }
        if !madeHere {
            self = .received(from: originName)
        } else {
            self = shared ? .shared : .local
        }
    }

    /// "local", "shared", "shared, from Folio" (what VoiceOver says).
    public var spoken: String {
        switch self {
        case .local: tr("local")
        case .shared: tr("shared")
        case .received(let name): name.map { tr("shared") + ", " + tr("from %@", $0) } ?? tr("shared")
        }
    }
}

/// Why this phone may use the cloud.
public enum CloudAccess: Equatable, Sendable {
    case subscription
    case testFlight
    /// The one-time free sample.
    case trial
    /// An approval is stored or the store has not answered yet: nothing to say.
    case granted
    case none

    /// `testFlight`: whether this copy came from TestFlight, `nil` while the
    /// store has not said. Only a copy known to be from the App Store
    /// without any approval has no access.
    public init(entitled: Bool, grantClass: String?, hasApproval: Bool, testFlight: Bool?) {
        switch grantClass {
        case _ where entitled: self = .subscription
        case "subscription", "pack": self = .subscription
        case "beta", "review": self = .testFlight
        case "trial": self = .trial
        default:
            if testFlight == true {
                self = .testFlight
            } else {
                self = hasApproval || testFlight == nil ? .granted : .none
            }
        }
    }

    public var word: String? {
        switch self {
        case .subscription: tr("subscribed")
        case .testFlight: "TestFlight"
        case .trial: tr("trial")
        case .granted: nil
        case .none: tr("no subscription")
        }
    }
}
