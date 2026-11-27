import Foundation

/// What travels with a recording from the watch to the phone
/// (`WCSession.transferFile(_:metadata:)`). Property-list values only, and
/// all of them strings, so nothing depends on how numbers are bridged.
public struct WatchHandover: Sendable, Equatable {
    public var id: UUID
    public var kind: RecordingKindKey
    public var startedMs: UInt64
    public var durationMs: UInt64
    public var mime: String
    public var markers: [UInt64]

    public init(id: UUID = UUID(), kind: RecordingKindKey, startedMs: UInt64, durationMs: UInt64,
                mime: String = "audio/mp4", markers: [UInt64] = []) {
        self.id = id
        self.kind = kind
        self.startedMs = startedMs
        self.durationMs = durationMs
        self.mime = mime
        self.markers = markers
    }

    public var metadata: [String: Any] {
        [
            "nv.v": "1",
            "nv.id": id.uuidString,
            "nv.kind": kind.rawValue,
            "nv.started": String(startedMs),
            "nv.duration": String(durationMs),
            "nv.mime": mime,
            "nv.markers": markers.map(String.init).joined(separator: ","),
        ]
    }

    public init?(metadata: [String: Any]?) {
        guard let m = metadata,
              let idS = m["nv.id"] as? String, let id = UUID(uuidString: idS),
              let started = (m["nv.started"] as? String).flatMap(UInt64.init),
              let duration = (m["nv.duration"] as? String).flatMap(UInt64.init) else { return nil }
        self.id = id
        kind = (m["nv.kind"] as? String).flatMap(RecordingKindKey.init(rawValue:)) ?? .memo
        startedMs = started
        durationMs = duration
        mime = m["nv.mime"] as? String ?? "audio/mp4"
        markers = (m["nv.markers"] as? String ?? "").split(separator: ",").compactMap { UInt64($0) }
    }

    /// File extension for the inbox copy.
    public var fileExtension: String {
        switch mime {
        case "audio/wav", "audio/x-wav": "wav"
        default: "m4a"
        }
    }
}

/// What the watch asks the phone to do (`WCSession.sendMessage`).
public enum WatchCommand: String, Sendable {
    /// Start a recording on the phone (the phone is in the pocket, the
    /// better microphone; the watch is the remote).
    case startOnPhone = "start"
    case stopOnPhone = "stop"
    case markerOnPhone = "marker"

    public var message: [String: Any] { ["nv.cmd": rawValue] }

    public init?(message: [String: Any]) {
        guard let c = message["nv.cmd"] as? String, let v = WatchCommand(rawValue: c) else { return nil }
        self = v
    }
}

/// The phone's receipt for a take (`WCSession.transferUserInfo`), sent once
/// the take is safe in the app's inbox. Only then does the watch delete its
/// copy: a finished file transfer only means the phone's system has it.
public enum WatchAck {
    static let key = "nv.ack"

    public static func userInfo(for id: UUID) -> [String: Any] {
        [key: id.uuidString]
    }

    public static func id(in userInfo: [String: Any]) -> UUID? {
        (userInfo[key] as? String).flatMap(UUID.init(uuidString:))
    }
}

/// Ids of the watch takes the phone already took, oldest first. A take the
/// watch sends again (its receipt was still on the way when the watch app
/// restarted) is acknowledged again but not imported twice.
public struct ReceivedTakes: Codable, Sendable, Equatable {
    public static let fileName = "watch-received.json"
    public static let limit = 512

    public private(set) var ids: [UUID] = []

    public init() {}

    public func contains(_ id: UUID) -> Bool { ids.contains(id) }

    public mutating func insert(_ id: UUID) {
        guard !contains(id) else { return }
        ids.append(id)
        if ids.count > Self.limit { ids.removeFirst(ids.count - Self.limit) }
    }

    public static func load(from url: URL) -> ReceivedTakes {
        guard let data = try? Data(contentsOf: url),
              let v = try? JSONDecoder().decode(ReceivedTakes.self, from: data) else { return ReceivedTakes() }
        return v
    }

    public func save(to url: URL) throws {
        try JSONEncoder().encode(self).write(to: url, options: [.atomic])
    }
}
