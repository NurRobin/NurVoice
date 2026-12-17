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

    public init(name: String, computeOnly: Bool, paired: Bool, reachable: Bool, measuring: Bool, minuteSeconds: Double?) {
        self.name = name
        self.computeOnly = computeOnly
        self.paired = paired
        self.reachable = reachable
        self.measuring = measuring
        self.minuteSeconds = minuteSeconds
    }

    /// The row is dimmed: the device cannot take a job now.
    public var dimmed: Bool { !reachable }

    /// The quiet word under the name; the full role says nothing.
    public var hint: String? { computeOnly ? tr("computes only") : nil }

    /// The number on the right: the measured time for a minute, "measuring…"
    /// while there is none, nothing for a device this phone is not paired
    /// with (it can only be told "not paired").
    public var number: String? {
        guard paired else { return tr("not paired") }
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
