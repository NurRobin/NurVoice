import Foundation

/// What the app tells the places outside it (widgets, Control Center,
/// the watch, CarPlay): is a recording running, since when, and how much
/// is still on its way to the PC. The app writes it to the App Group on
/// every change and then asks those places to reload; none of them polls.
public struct RecorderStatus: Codable, Sendable, Equatable {
    public var recording: Bool
    public var interrupted: Bool
    public var kind: RecordingKindKey?
    /// Start of the running clock (pauses shifted out), ms since 1970.
    public var clockStartMs: UInt64?
    /// Queue items that are not finished yet.
    public var openItems: Int
    /// Short line about the newest item ("Waiting at the PC", "Transcript ready").
    public var latest: String?
    /// The active PC's name and whether it answered last time; nil without a PC.
    public var pcName: String?
    public var pcReachable: Bool?
    public var updatedMs: UInt64

    public init(recording: Bool = false, interrupted: Bool = false, kind: RecordingKindKey? = nil,
                clockStartMs: UInt64? = nil, openItems: Int = 0, latest: String? = nil, pcName: String? = nil,
                pcReachable: Bool? = nil, updatedMs: UInt64 = 0) {
        self.recording = recording
        self.interrupted = interrupted
        self.kind = kind
        self.clockStartMs = clockStartMs
        self.openItems = openItems
        self.latest = latest
        self.pcName = pcName
        self.pcReachable = pcReachable
        self.updatedMs = updatedMs
    }

    public static let idle = RecorderStatus()

    public static let fileName = "recorder-status.json"

    /// The status, or `.idle` when there is none or it cannot be read
    /// (device locked since boot, App Group missing).
    public static func read(from url: URL) -> RecorderStatus {
        guard let data = try? Data(contentsOf: url),
              let s = try? JSONDecoder().decode(RecorderStatus.self, from: data) else { return .idle }
        return s
    }

    /// Writes atomically. Returns false when nothing changed, so callers
    /// can skip reloading widgets.
    @discardableResult
    public func write(to url: URL) throws -> Bool {
        var old = RecorderStatus.read(from: url)
        old.updatedMs = updatedMs
        if old == self, FileManager.default.fileExists(atPath: url.path) { return false }
        let enc = JSONEncoder()
        enc.outputFormatting = [.sortedKeys]
        try FileManager.default.createDirectory(at: url.deletingLastPathComponent(), withIntermediateDirectories: true)
        try enc.encode(self).write(to: url, options: [.atomic])
        return true
    }

    /// As a property-list dictionary for `WCSession.updateApplicationContext`.
    public var applicationContext: [String: Any] {
        guard let data = try? JSONEncoder().encode(self) else { return [:] }
        return [Self.contextKey: data]
    }

    public init?(applicationContext: [String: Any]) {
        guard let data = applicationContext[Self.contextKey] as? Data,
              let s = try? JSONDecoder().decode(RecorderStatus.self, from: data) else { return nil }
        self = s
    }

    static let contextKey = "nv.status"
}

// MARK: - Pushes

/// The alerts NurVoice Connect and the node send (`loc-key` NV_*).
public enum PushAlert: String, Sendable, CaseIterable {
    case transcriptReady = "transcript_ready"
    case jobFailed = "job_failed"
    case syncConflict = "sync_conflict"

    public var locKey: String {
        switch self {
        case .transcriptReady: "NV_TRANSCRIPT_READY"
        case .jobFailed: "NV_JOB_FAILED"
        case .syncConflict: "NV_SYNC_CONFLICT"
        }
    }

    init?(locKey: String) {
        guard let a = Self.allCases.first(where: { $0.locKey == locKey || $0.rawValue == locKey }) else { return nil }
        self = a
    }

    /// Text of the notification; with the recording's local title when known.
    public func title(recording: String?) -> String {
        switch self {
        case .transcriptReady: recording.map { tr("Transcript ready: %@", $0) } ?? tr("Transcript ready")
        case .jobFailed: recording.map { tr("Transcription failed: %@", $0) } ?? tr("Transcription failed")
        case .syncConflict: tr("Sync conflict")
        }
    }

    public var body: String {
        switch self {
        case .transcriptReady: tr("Tap to read it.")
        case .jobFailed: tr("The queue says why.")
        case .syncConflict: tr("A note was changed on two devices. Both versions are kept.")
        }
    }
}

/// The content-free push of NurVoice Connect or a node: `aps` plus an `nv`
/// object with `kind`, `key` and `job`. Older node builds put `job` at the
/// top level and the key in `loc-key`; both are read.
public struct PushPayload: Sendable, Equatable {
    public var kind: String?
    public var alert: PushAlert?
    public var job: String?

    public init(kind: String? = nil, alert: PushAlert? = nil, job: String? = nil) {
        self.kind = kind
        self.alert = alert
        self.job = job
    }

    public init(userInfo: [AnyHashable: Any]) {
        let nv = userInfo["nv"] as? [String: Any] ?? [:]
        kind = nv["kind"] as? String
        job = (nv["job"] as? String) ?? (userInfo["job"] as? String)
        if let key = nv["key"] as? String {
            alert = PushAlert(rawValue: key)
        }
        if alert == nil,
           let aps = userInfo["aps"] as? [String: Any],
           let a = aps["alert"] as? [String: Any],
           let loc = a["loc-key"] as? String {
            alert = PushAlert(locKey: loc)
        }
        if kind == nil, alert != nil { kind = "alert" }
    }
}

/// A recording may be transcribed again. Only the same completed job
/// replaces a local alert, never a failure or another job of that recording.
public enum TranscriptNotice {
    public static func identifier(_ job: String?) -> String? {
        job.flatMap(UUID.init(uuidString:))?.uuidString.lowercased()
    }

    /// The extension receives the push before willPresent. Receipt of that
    /// same push is not evidence that a banner was shown.
    public static func shouldPresent(remote: Bool, localDelivered: Bool, remoteReceived: Bool,
                                     alreadyPresented: Bool) -> Bool {
        !alreadyPresented && !localDelivered && (remote || !remoteReceived)
    }

    public static func quietReplacement(localDelivered: Bool, previousPush: Bool) -> Bool {
        localDelivered || previousPush
    }

    public static func shouldPost(job: String?, received: Bool, delivered: [PushPayload]) -> Bool {
        guard let id = identifier(job) else { return true }
        return !received && !delivered.contains {
            $0.alert == .transcriptReady && identifier($0.job) == id
        }
    }
}

/// Which job belongs to which recording and title, so a notification
/// service extension can name the recording without opening the core's
/// database (it may not, see the share extension) and without the title
/// ever passing through Apple or Connect. Small, capped, App Group file.
public struct NoticeIndex: Codable, Sendable, Equatable {
    public struct Entry: Codable, Sendable, Equatable {
        public var job: String
        public var recording: String
        public var title: String?
        public var addedMs: UInt64

        public init(job: String, recording: String, title: String?, addedMs: UInt64) {
            self.job = job
            self.recording = recording
            self.title = title
            self.addedMs = addedMs
        }
    }

    public static let limit = 200
    public static let fileName = "notice-index.json"

    public private(set) var entries: [Entry] = []

    public init(entries: [Entry] = []) {
        self.entries = entries
    }

    /// Adds or replaces the entry of a job; the oldest go beyond the limit.
    public mutating func record(_ e: Entry) {
        entries.removeAll { $0.job == e.job }
        entries.append(e)
        if entries.count > Self.limit {
            entries.sort { $0.addedMs < $1.addedMs }
            entries.removeFirst(entries.count - Self.limit)
        }
    }

    public func lookup(job: String) -> Entry? {
        entries.last { $0.job.caseInsensitiveCompare(job) == .orderedSame }
    }

    public static func read(from url: URL) -> NoticeIndex {
        guard let data = try? Data(contentsOf: url),
              let i = try? JSONDecoder().decode(NoticeIndex.self, from: data) else { return NoticeIndex() }
        return i
    }

    public func write(to url: URL) throws {
        try FileManager.default.createDirectory(at: url.deletingLastPathComponent(), withIntermediateDirectories: true)
        try JSONEncoder().encode(self).write(to: url, options: [.atomic])
    }
}
