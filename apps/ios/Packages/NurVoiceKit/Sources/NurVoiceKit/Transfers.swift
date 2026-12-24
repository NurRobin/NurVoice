import Foundation

/// The `taskDescription` of a background `URLSessionTask`, as the core
/// hands it out: `up:<item>`, `res:<item>`, `bup:<item>`, `bres:<item>`,
/// `blob:<hash>:<start>`, `dl:<hash>`. The app only needs to know which
/// kind of task to create and whether a task belongs to the core at all.
public enum TransferID: Equatable, Sendable {
    case upload(item: Int64)
    case result(item: Int64)
    case bridgeUpload(item: Int64)
    case bridgeResult(item: Int64)
    case blobChunk(hash: String, start: UInt64)
    case download(hash: String)

    public init?(_ text: String) {
        guard let colon = text.firstIndex(of: ":") else { return nil }
        let kind = text[..<colon]
        let rest = text[text.index(after: colon)...]
        switch kind {
        case "up", "res", "bup", "bres", "bwait":
            // ":<n>" follows once the recording was kept on this phone; only
            // the core reads it
            let parts = rest.split(separator: ":", maxSplits: 1, omittingEmptySubsequences: false)
            guard let item = Int64(parts[0]), parts.count == 1 || UInt64(parts[1]) != nil else { return nil }
            switch kind {
            case "up": self = .upload(item: item)
            case "res": self = .result(item: item)
            case "bup": self = .bridgeUpload(item: item)
            default: self = .bridgeResult(item: item)
            }
        case "blob":
            guard let c = rest.lastIndex(of: ":"),
                  let start = UInt64(rest[rest.index(after: c)...]),
                  Self.isHash(rest[..<c]) else { return nil }
            self = .blobChunk(hash: String(rest[..<c]), start: start)
        case "dl":
            guard Self.isHash(rest) else { return nil }
            self = .download(hash: String(rest))
        default:
            return nil
        }
    }

    public var text: String {
        switch self {
        case .upload(let i): "up:\(i)"
        case .result(let i): "res:\(i)"
        case .bridgeUpload(let i): "bup:\(i)"
        case .bridgeResult(let i): "bres:\(i)"
        case .blobChunk(let h, let s): "blob:\(h):\(s)"
        case .download(let h): "dl:\(h)"
        }
    }

    /// Upload tasks send a body file; the others are download tasks whose
    /// answer lands in a file (a long poll may take up to a minute).
    public var isUpload: Bool {
        switch self {
        case .upload, .bridgeUpload, .blobChunk: true
        default: false
        }
    }

    /// The queue item the transfer belongs to.
    public var item: Int64? {
        switch self {
        case .upload(let i), .result(let i), .bridgeUpload(let i), .bridgeResult(let i): i
        default: nil
        }
    }

    static func isHash<S: StringProtocol>(_ s: S) -> Bool {
        s.count == 64 && s.allSatisfy { $0.isHexDigit && !$0.isUppercase }
    }
}

/// Session tasks that were cancelled because their recording stays on this
/// phone. Until the session has let go of one it still counts as in flight, so
/// that the job is not sent a second time beside it.
public struct RevokedTransfers: Sendable {
    public struct Entry: Sendable, Equatable {
        public var task: Int
        public var transfer: String
        /// Not cancelled and not finished.
        public var active: Bool

        public init(task: Int, transfer: String, active: Bool) {
            self.task = task
            self.transfer = transfer
            self.active = active
        }
    }

    private var tasks: Set<Int> = []

    public init() {}

    /// The tasks to cancel now, given the transfers the core takes back.
    public mutating func revoke(_ transfers: [String], among entries: [Entry]) -> Set<Int> {
        let named = Set(transfers)
        let ending = Set(entries.filter { $0.active && named.contains($0.transfer) }.map(\.task))
        tasks.formUnion(ending)
        return ending
    }

    /// What the core has to take as still running.
    public func inFlight(_ entries: [Entry]) -> [String] {
        entries.filter { $0.active || tasks.contains($0.task) }.map(\.transfer)
    }

    /// The session let go of a task. True: it was one of these, so its job
    /// can be planned anew.
    public mutating func ended(_ task: Int) -> Bool {
        tasks.remove(task) != nil
    }
}

/// Parses a `Retry-After` value in seconds (the node never sends dates).
public func retryAfterSeconds(_ value: String?) -> UInt32? {
    guard let v = value?.trimmingCharacters(in: .whitespaces), let n = UInt32(v) else { return nil }
    return n
}

/// Maps a file to the MIME type the core and the node understand, the
/// same table as the core's `extension_for` in reverse.
public enum MediaType {
    public static let byExtension: [String: String] = [
        "m4a": "audio/mp4",
        "mp4": "video/mp4",
        "mov": "video/quicktime",
        "aac": "audio/aac",
        "ogg": "audio/ogg",
        "opus": "audio/ogg",
        "oga": "audio/ogg",
        "mp3": "audio/mpeg",
        "wav": "audio/wav",
        "flac": "audio/flac",
        "webm": "audio/webm",
        "amr": "audio/amr",
    ]

    public static func mime(forExtension ext: String) -> String? {
        byExtension[ext.lowercased()]
    }

    public static func mime(for url: URL) -> String? {
        mime(forExtension: url.pathExtension)
    }

    /// Imported files are short voice messages or longer audio; a video
    /// (a filmed talk) is treated like a conversation.
    public static func kind(forMime mime: String, durationMs: UInt64) -> RecordingKindKey {
        if mime.hasPrefix("video/") { return .meeting }
        return durationMs > 5 * 60_000 ? .note : .memo
    }
}
