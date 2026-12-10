import Foundation

/// The recording the record screen shows as its result, kept on disk so a
/// restart of the app shows it again. Only a recording the core already
/// has is stored, and it is restored only while that recording is valid.
public struct LastResult: Codable, Equatable, Sendable {
    public static let fileName = "last-result.json"

    public var journal: UUID
    public var kind: RecordingKindKey
    public var recordedMs: UInt64
    public var recording: String

    public init(journal: UUID, kind: RecordingKindKey, recordedMs: UInt64, recording: String) {
        self.journal = journal
        self.kind = kind
        self.recordedMs = recordedMs
        self.recording = recording
    }

    public static func load(from url: URL) -> LastResult? {
        guard let data = try? Data(contentsOf: url) else { return nil }
        return try? JSONDecoder().decode(LastResult.self, from: data)
    }

    public func save(to url: URL) throws {
        try JSONEncoder().encode(self).write(to: url, options: [.atomic])
    }

    public static func clear(at url: URL) {
        try? FileManager.default.removeItem(at: url)
    }

    /// The stored result, if its recording is still valid (present and not
    /// in the trash); an invalid one is removed from disk.
    public static func restore(from url: URL, isValid: (String) -> Bool) -> LastResult? {
        guard let stored = load(from: url) else { return nil }
        guard isValid(stored.recording) else {
            clear(at: url)
            return nil
        }
        return stored
    }
}
