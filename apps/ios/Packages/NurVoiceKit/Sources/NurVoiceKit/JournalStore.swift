import Foundation

/// Keeps one folder per recording in progress: the segment files and
/// `journal.json`. Writes are atomic (temporary file, then rename), so a
/// crash leaves either the old or the new journal, never half of one.
public struct JournalStore: Sendable {
    public let root: URL
    public static let journalName = "journal.json"

    public init(root: URL) {
        self.root = root
    }

    public func folder(for id: UUID) -> URL {
        root.appendingPathComponent(id.uuidString.lowercased(), isDirectory: true)
    }

    public func url(of file: String, in id: UUID) -> URL {
        folder(for: id).appendingPathComponent(file)
    }

    /// Creates the folder and writes the first journal.
    public func create(_ journal: RecordingJournal) throws {
        try FileManager.default.createDirectory(at: folder(for: journal.id), withIntermediateDirectories: true)
        try save(journal)
    }

    public func save(_ journal: RecordingJournal) throws {
        let enc = JSONEncoder()
        enc.outputFormatting = [.sortedKeys]
        let data = try enc.encode(journal)
        try data.write(to: folder(for: journal.id).appendingPathComponent(Self.journalName), options: [.atomic])
    }

    public func load(_ id: UUID) throws -> RecordingJournal {
        let data = try Data(contentsOf: folder(for: id).appendingPathComponent(Self.journalName))
        return try JSONDecoder().decode(RecordingJournal.self, from: data)
    }

    /// Every journal on disk that is not handed over yet, oldest first.
    /// Folders without a readable journal are reported separately so the
    /// app can show them instead of silently deleting audio.
    public func pending() -> (journals: [RecordingJournal], unreadable: [URL]) {
        let fm = FileManager.default
        guard let entries = try? fm.contentsOfDirectory(at: root, includingPropertiesForKeys: nil) else {
            return ([], [])
        }
        var out: [RecordingJournal] = []
        var bad: [URL] = []
        for dir in entries {
            guard let id = UUID(uuidString: dir.lastPathComponent) else { continue }
            if let j = try? load(id) {
                if j.state != .handedOver { out.append(j) }
            } else {
                bad.append(dir)
            }
        }
        return (out.sorted { $0.startedMs < $1.startedMs }, bad)
    }

    /// The core gave a recording another id: a handover that stopped half way
    /// goes on with it.
    public func replace(recording old: String, with new: String) {
        for var j in pending().journals where j.recording == old {
            j.recording = new
            try? save(j)
        }
    }

    /// Removes a recording's folder after the core took everything.
    public func remove(_ id: UUID) throws {
        let dir = folder(for: id)
        if FileManager.default.fileExists(atPath: dir.path) {
            try FileManager.default.removeItem(at: dir)
        }
    }
}
