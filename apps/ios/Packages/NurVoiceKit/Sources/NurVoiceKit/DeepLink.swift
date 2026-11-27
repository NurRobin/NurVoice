import Foundation

/// A `nurvoice://` link the app was opened with.
///
/// - `nurvoice://record?kind=memo&key=…` (lock screen widget; without the
///   widget key it only opens the app)
/// - `nurvoice://pair/NV1…` (QR code opened with the camera app)
/// - `nurvoice://queue` (status widget)
/// - `nurvoice://radiomic`
public enum DeepLink: Equatable, Sendable {
    case record(kind: RecordingKindKey, key: String?)
    /// The whole link; the pairing view reads the ticket from it.
    case pair(code: String)
    case queue
    case radioMic

    public init?(url: URL) {
        guard url.scheme?.lowercased() == "nurvoice" else { return nil }
        switch url.host?.lowercased() {
        case "record":
            let items = URLComponents(url: url, resolvingAgainstBaseURL: false)?.queryItems ?? []
            let kind = items.first { $0.name == "kind" }?.value
                .flatMap(RecordingKindKey.init(rawValue:)) ?? .memo
            self = .record(kind: kind, key: items.first { $0.name == "key" }?.value)
        case "pair":
            self = .pair(code: url.absoluteString)
        case "queue":
            self = .queue
        case "radiomic":
            self = .radioMic
        default:
            return nil
        }
    }

    /// Whether the link may act while the app lock is closed. Starting a
    /// recording from the app's own widget shows nothing of the archive;
    /// everything else opens a view and waits for the unlock.
    public var runsWhileLocked: Bool {
        if case .record = self { return true }
        return false
    }

    fileprivate var slot: Int {
        switch self {
        case .record: 0
        case .pair: 1
        case .queue: 2
        case .radioMic: 3
        }
    }
}

/// Holds deep links that arrive while the app is locked and hands them out
/// once it is unlocked, so no sheet opens above the lock cover.
public struct DeferredLinks: Sendable {
    public private(set) var pending: [DeepLink] = []

    public init() {}

    /// The link if it may run now; otherwise it is kept (a newer link of
    /// the same kind replaces an older one) and nil is returned.
    public mutating func admit(_ link: DeepLink, locked: Bool) -> DeepLink? {
        if !locked || link.runsWhileLocked { return link }
        pending.removeAll { $0.slot == link.slot }
        pending.append(link)
        return nil
    }

    /// The kept links in arrival order, emptied.
    public mutating func release() -> [DeepLink] {
        defer { pending = [] }
        return pending
    }
}
