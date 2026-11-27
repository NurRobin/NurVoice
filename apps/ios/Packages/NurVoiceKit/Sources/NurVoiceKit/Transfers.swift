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
        case "up", "res", "bup", "bres":
            guard let item = Int64(rest) else { return nil }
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
