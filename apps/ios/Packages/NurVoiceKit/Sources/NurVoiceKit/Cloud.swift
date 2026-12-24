import Foundation

/// Where the cloud stands for this phone, mirroring the core's
/// `CloudState` (the bindings are not part of this package).
public enum CloudStateKey: Equatable, Sendable {
    case off
    case notConfigured
    case noGrant
    /// The grant names another processor than the one agreed to.
    case needsConsent(processor: String)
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
        case .off, .notConfigured, .needsConsent, .valid, .refused: false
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
        /// The grant names a processor the user has not agreed to yet.
        case needsConsent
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
        case .needsConsent:
            kind = .needsConsent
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

    /// The cloud works and a purchase can be made now: the approval is
    /// there (the processor in the purchase text comes from it).
    public var canBuy: Bool { kind == .active || kind == .waiting || kind == .dailyLimit }

    /// The word beside the switch, without the date.
    public var shortWord: String { kind == .active ? tr("active") : word() }

    public func word(locale: Locale = .current, calendar: Calendar = .current) -> String {
        switch kind {
        case .off: tr("off")
        case .settingUp: tr("setting up")
        case .active:
            until.map { tr("active until %@", Clock.date($0, "dM", locale: locale, calendar: calendar)) } ?? tr("active")
        case .waiting: tr("waiting")
        case .dailyLimit: tr("daily limit")
        case .blocked: tr("blocked")
        case .needsConsent: tr("needs consent")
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

/// Why the cloud holds a job back, mirroring the core's `WaitReason`.
public enum WaitKey: Equatable, Sendable {
    case trialUsed, monthlyLimit, dailyLimit, budget, processorBusy
}

public extension CloudWords {
    /// The state word of a waiting cloud job. The reason the node gave
    /// decides; without one (an older node, the cloud's own 429) the time
    /// and message guess as before ([`isDailyLimit`]). A used-up sample
    /// waits for a purchase, not for tomorrow, however far its next try is.
    static func waitBlock(_ reason: WaitKey?, detail: String?, retryAtMs: UInt64?, now: Date = Date()) -> BlockKey {
        switch reason {
        case .trialUsed, .monthlyLimit, .processorBusy: .cloudWaiting
        case .dailyLimit, .budget: .cloudDailyLimit
        case nil: isDailyLimit(detail: detail, retryAtMs: retryAtMs, now: now) ? .cloudDailyLimit : .cloudWaiting
        }
    }

    /// Whether a waiting job gets the purchase key: the sample is used up,
    /// or the month is, and there is something to buy (`canBuy`: the store
    /// sells it and no subscription is active yet).
    static func offersPurchase(_ reason: WaitKey?, canBuy: Bool) -> Bool {
        canBuy && (reason == .trialUsed || reason == .monthlyLimit)
    }

    /// A subscription entitlement is active but the stored approval is
    /// not a subscription's: ask the gate again (a purchase on another
    /// device, a renewal, a restore).
    static func wantsUpgrade(entitled: Bool, grantClass: String?) -> Bool {
        entitled && grantClass != nil && grantClass != "subscription" && grantClass != "pack"
    }
}

/// Who computes, for the texts before a purchase and for the question when
/// the processor changes: the processor's id from the grant as a name and
/// the country it sits in.
public enum CloudProcessor {
    public static func name(_ id: String) -> String {
        switch id.lowercased() {
        case "groq": "Groq (USA)"
        case "media": tr("the developer’s machine")
        default: id
        }
    }
}

/// The product ids of the monthly subscription, from the build's Info.plist
/// (`NVSubscriptionProducts`, comma-separated). Empty: the build sells
/// nothing and the app shows no purchase.
public enum SubscriptionProducts {
    public static func ids(_ value: String?) -> [String] {
        var seen = Set<String>()
        return (value ?? "").split(separator: ",")
            .map { $0.trimmingCharacters(in: .whitespacesAndNewlines) }
            .filter { !$0.isEmpty && seen.insert($0).inserted }
    }

    /// The most transactions the gate reads in one request.
    public static let maxTransactions = 4

    /// The transactions to send with a grant request: those of our
    /// products, newest first, at most [`maxTransactions`].
    public static func pick(_ held: [(jws: String, productID: String, purchased: Date)], products: [String]) -> [String] {
        held.filter { products.contains($0.productID) }
            .sorted { $0.purchased > $1.purchased }
            .prefix(maxTransactions)
            .map(\.jws)
    }
}

/// What the store says about a subscription, mirrored from `Product`: what
/// the purchase screen and the cloud row show.
public struct SubscriptionTerms: Equatable, Sendable {
    public enum Unit: Equatable, Sendable { case day, week, month, year }

    public var productID: String
    /// `Product.displayPrice`, as the store formats it.
    public var price: String
    public var unit: Unit
    public var unitCount: Int
    /// A free introductory period the person can still use, from
    /// `subscription.introductoryOffer` (`paymentMode == .freeTrial`) and
    /// `isEligibleForIntroOffer`.
    public var freeIntro: (count: Int, unit: Unit)?

    public init(productID: String, price: String, unit: Unit, unitCount: Int = 1, freeIntro: (count: Int, unit: Unit)? = nil) {
        self.productID = productID
        self.price = price
        self.unit = unit
        self.unitCount = unitCount
        self.freeIntro = freeIntro
    }

    public static func == (a: Self, b: Self) -> Bool {
        a.productID == b.productID && a.price == b.price && a.unit == b.unit && a.unitCount == b.unitCount
            && a.freeIntro?.count == b.freeIntro?.count && a.freeIntro?.unit == b.freeIntro?.unit
    }

    /// "4,99 € / month".
    public var priceText: String {
        if unitCount == 1 {
            switch unit {
            case .day: return tr("%@ / day", price)
            case .week: return tr("%@ / week", price)
            case .month: return tr("%@ / month", price)
            case .year: return tr("%@ / year", price)
            }
        }
        switch unit {
        case .day: return tr("%@ / %lld days", price, unitCount)
        case .week: return tr("%@ / %lld weeks", price, unitCount)
        case .month: return tr("%@ / %lld months", price, unitCount)
        case .year: return tr("%@ / %lld years", price, unitCount)
        }
    }

    /// "first month free", when there is a free introduction.
    public var introText: String? {
        guard let i = freeIntro else { return nil }
        if i.count == 1 {
            switch i.unit {
            case .day: return tr("first day free")
            case .week: return tr("first week free")
            case .month: return tr("first month free")
            case .year: return tr("first year free")
            }
        }
        switch i.unit {
        case .day: return tr("first %lld days free", i.count)
        case .week: return tr("first %lld weeks free", i.count)
        case .month: return tr("first %lld months free", i.count)
        case .year: return tr("first %lld years free", i.count)
        }
    }
}
