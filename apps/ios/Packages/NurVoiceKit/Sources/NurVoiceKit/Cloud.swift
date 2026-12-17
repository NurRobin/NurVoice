import Foundation

/// Where the cloud stands for this phone, mirroring the core's
/// `CloudState` (the bindings are not part of this package).
public enum CloudStateKey: Equatable, Sendable {
    case off
    case notConfigured
    case noGrant
    case valid(expiresAt: Int64)
    case expiresSoon(expiresAt: Int64)
    case refused(CloudRefusalKey, retryAtMs: UInt64?)
}

/// What the gate or the cloud refused, mirroring the core's `CloudRefusal`.
public enum CloudRefusalKey: Equatable, Sendable {
    case reattest, blocked, later, other
}

public extension CloudStateKey {
    /// The app has to ask the gate for an approval now: none yet, one that
    /// ends soon, or one the gate wants attested again. A refusal that
    /// says "later" is waited out, a block is not asked about again.
    var wantsGrant: Bool {
        switch self {
        case .noGrant, .expiresSoon, .refused(.reattest, _): true
        case .off, .notConfigured, .valid, .refused: false
        }
    }
}

/// The cloud row on the devices page: one word for the state.
public struct CloudLine: Equatable, Sendable {
    public enum Kind: Equatable, Sendable {
        /// The switch is off: nothing leaves the own devices.
        case off
        /// On, and the approval is being got.
        case settingUp
        case active
        case waiting
        case dailyLimit
        case blocked
        /// This phone or build cannot use the cloud (no App Attest, no
        /// target, no Connect server).
        case unavailable
    }

    public var kind: Kind
    /// End of the approval, for `.active`.
    public var until: Date?

    /// `attestSupported`: `DCAppAttestService.isSupported`. `enabled`: the
    /// switch, which the state alone does not say once the cloud is not
    /// configured.
    public init(state: CloudStateKey, enabled: Bool, attestSupported: Bool, now: Date = Date()) {
        until = nil
        guard attestSupported else {
            kind = .unavailable
            return
        }
        switch state {
        case .off:
            kind = enabled ? .settingUp : .off
        case .notConfigured:
            kind = .unavailable
        case .noGrant, .refused(.reattest, _):
            kind = .settingUp
        case .valid(let at), .expiresSoon(let at):
            kind = .active
            until = Date(timeIntervalSince1970: Double(at))
        case .refused(.blocked, let retry):
            // a block is tried again after a day; once that is due it is no
            // longer shown as a block
            let due = retry.map { $0 <= UInt64(max(0, now.timeIntervalSince1970) * 1000) } ?? false
            kind = due ? .waiting : .blocked
        case .refused(.later, let retry):
            kind = CloudWords.isDailyLimit(detail: nil, retryAtMs: retry, now: now) ? .dailyLimit : .waiting
        case .refused(.other, _):
            kind = .waiting
        }
    }

    public var isOn: Bool { kind != .off && kind != .unavailable }

    public func word(locale: Locale = .current, calendar: Calendar = .current) -> String {
        switch kind {
        case .off: tr("off")
        case .settingUp: tr("setting up")
        case .active:
            until.map { tr("active until %@", Clock.date($0, "dM", locale: locale, calendar: calendar)) } ?? tr("active")
        case .waiting: tr("waiting")
        case .dailyLimit: tr("daily limit")
        case .blocked: tr("blocked")
        case .unavailable: tr("not available")
        }
    }
}

public enum CloudWords {
    /// The fixed message of the gate's 401 for an assertion by a key it does
    /// not know (`MSG_UNKNOWN_KEY` in the protocol crate). Only this answer
    /// makes the app attest a new key.
    public static let unknownKeyMessage = "unknown key"

    /// Whether the gate's answer is the 401 "unknown key" (its error body
    /// `{"error":{"message":"unknown key",...}}`).
    public static func isUnknownKey(status: UInt16, body: Data) -> Bool {
        guard status == 401,
              let json = try? JSONSerialization.jsonObject(with: body) as? [String: Any],
              let error = json["error"] as? [String: Any],
              let message = error["message"] as? String else { return false }
        return message == unknownKeyMessage
    }

    /// What a queue item's `origin` says for the cloud (the core's `CLOUD_ORIGIN`).
    public static let origin = "cloud"

    /// A wait that lasts into the next day is the daily limit, not a
    /// short queue: the retry time is hours away, or the cloud's own
    /// message says so ("… for today", "the daily audio limit").
    public static func isDailyLimit(detail: String?, retryAtMs: UInt64?, now: Date = Date()) -> Bool {
        if let d = detail?.lowercased(), d.contains("today") || d.contains("daily") { return true }
        guard let at = retryAtMs else { return false }
        let nowMs = UInt64(max(0, now.timeIntervalSince1970) * 1000)
        return at > nowMs && at - nowMs > 2 * 3600 * 1000
    }
}

/// The fixed values of the cloud in a build (Info.plist, from
/// project.yml): the gate's public key and the cloud node's bridge key,
/// 64 hex digits each. An empty or malformed value means: this build has
/// no cloud.
public enum CloudKeys {
    public static func normalized(_ value: String?) -> String? {
        guard let v = value?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased(),
              v.count == 64, v.allSatisfy({ $0.isASCII && $0.isHexDigit }) else { return nil }
        return v
    }
}
