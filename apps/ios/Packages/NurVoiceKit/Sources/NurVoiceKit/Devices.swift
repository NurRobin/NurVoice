import Foundation

/// How a device reads on the devices page, mirroring the core's
/// `DeviceInfo` (the bindings are not part of this package): its name,
/// what it is in the group, and the number measured for it.
public struct DeviceLine: Equatable, Sendable {
    public var name: String
    /// The role "computes only": no archive, no sync, both ways.
    public var computeOnly: Bool
    /// The phone holds a token for it.
    public var paired: Bool
    public var reachable: Bool
    /// No measurement behind a number yet.
    public var measuring: Bool
    /// Seconds until a minute of audio is transcribed there.
    public var minuteSeconds: Double?
    /// Whose it is, as the user said when pairing.
    public var ownership: Ownership
    /// The switch of a machine that is not the user's own.
    public var enabled: Bool

    public init(name: String, computeOnly: Bool, paired: Bool, reachable: Bool, measuring: Bool, minuteSeconds: Double?,
                ownership: Ownership = .mine, enabled: Bool = false) {
        self.name = name
        self.computeOnly = computeOnly
        self.paired = paired
        self.reachable = reachable
        self.measuring = measuring
        self.minuteSeconds = minuteSeconds
        self.ownership = ownership
        self.enabled = enabled
    }

    /// The row is dimmed: the device cannot take a job now, or it is
    /// someone else's machine with its switch off.
    public var dimmed: Bool { !reachable || (ownership == .foreign && !enabled) }

    /// The quiet word under the name; the full role says nothing.
    public var hint: String? { computeOnly ? tr("computes only") : nil }

    /// The number on the right: the measured time for a minute, "measuring…"
    /// while there is none, nothing for a device this phone is not paired
    /// with (it can only be told "not paired").
    public var number: String? {
        guard paired else { return tr("not paired") }
        // a machine whose switch is off is not asked and has no number
        if ownership == .foreign && !enabled { return nil }
        if let s = minuteSeconds { return PlaceWords.minute(seconds: s) }
        return measuring ? PlaceWords.measuring : nil
    }
}

public enum PlaceWords {
    /// "1 min ≈ 3 s": a minute of audio is transcribed there in about that time.
    public static func minute(seconds: Double) -> String {
        tr("1 min ≈ %@", duration(seconds))
    }

    public static var measuring: String { tr("measuring…") }

    /// Whole seconds up to a minute and a half, then whole minutes.
    static func duration(_ seconds: Double) -> String {
        guard seconds.isFinite else { return "–" }
        if seconds < 90 { return tr("%lld s", Int64(max(1, seconds.rounded()))) }
        return tr("%lld min", Int64((seconds / 60).rounded()))
    }
}

/// Whose a paired machine is. The user says it once when pairing; what the
/// machine says of itself is only the suggestion.
public enum Ownership: Equatable, Hashable, Sendable {
    /// The user's own PC: part of the group of their devices.
    case mine
    /// Someone else's machine: treated like the cloud.
    case foreign
    /// Not asked yet (nothing flows to it until the user answers).
    case unasked

    /// From the core's `own` (`nil`: not asked yet).
    public init(own: Bool?) {
        switch own {
        case .some(true): self = .mine
        case .some(false): self = .foreign
        case .none: self = .unasked
        }
    }

    /// The core's `own` for an answer; `nil` for no answer.
    public var own: Bool? {
        switch self {
        case .mine: true
        case .foreign: false
        case .unasked: nil
        }
    }

    /// What the question at pairing preselects from the machine's own word.
    /// A machine that said nothing preselects nothing: the user has to choose.
    public static func suggested(claimsOwn: Bool?) -> Ownership {
        Ownership(own: claimsOwn)
    }
}

/// What a sync says when it ends: a node not answered for yet has no sync
/// to report, so the sync names what is missing instead of "all synced".
public enum SyncNotice: Equatable, Sendable {
    /// A node waits for the answer "my pc" or "someone else's machine".
    case assignPc
    case allSynced
    case synced(received: Int, sent: Int)

    public init(unasked: Int, received: Int, sent: Int) {
        if unasked > 0 {
            self = .assignPc
        } else if received + sent == 0 {
            self = .allSynced
        } else {
            self = .synced(received: received, sent: sent)
        }
    }
}

/// The answers the sheet at the start collects: one per node not asked yet,
/// preselected from what the node said of itself.
public struct OwnershipAnswers: Equatable, Sendable {
    public private(set) var answers: [String: Ownership]

    public init(_ nodes: [(device: String, claimsOwn: Bool?)]) {
        answers = Dictionary(uniqueKeysWithValues: nodes.map { ($0.device, Ownership.suggested(claimsOwn: $0.claimsOwn)) })
    }

    public subscript(device: String) -> Ownership {
        get { answers[device] ?? .unasked }
        set { answers[device] = newValue }
    }

    /// The answers to write now: only for nodes that are still unasked at
    /// this moment (an answer given elsewhere in the meantime stands), and
    /// only those that are answered.
    public func writes(stillUnasked: Set<String>) -> [(device: String, own: Bool)] {
        answers.compactMap { id, a in
            guard stillUnasked.contains(id), let own = a.own else { return nil }
            return (id, own)
        }
        .sorted { $0.device < $1.device }
    }

    /// Every node has an answer; only then the sheet goes on.
    public var complete: Bool { !answers.isEmpty && !answers.values.contains(.unasked) }
}

/// What changing the answer afterwards does.
public struct OwnershipChange: Equatable, Sendable {
    /// Always confirmed: it changes what the machine may see and do.
    public let needsConfirmation = true
    /// The device list is brought level with the machine right after.
    public let syncsList: Bool

    public init?(from old: Ownership, to new: Ownership) {
        guard new != .unasked, old != new else { return nil }
        // a machine that becomes the user's own joins the list; one that
        // stops being it is only left out here, the other devices keep it
        syncsList = new == .mine
    }
}

/// The devices page: the user's own devices, someone else's machines, and
/// those not asked about yet, each in the order they came.
public struct DeviceSections<Device> {
    public var own: [Device] = []
    public var foreign: [Device] = []
    public var unasked: [Device] = []

    public init(_ devices: [Device], ownership: (Device) -> Ownership) {
        for d in devices {
            switch ownership(d) {
            case .mine: own.append(d)
            case .foreign: foreign.append(d)
            case .unasked: unasked.append(d)
            }
        }
    }
}
