import Foundation
import NurVoiceKit

/// userInfo keys of NurVoice's notices: the app's local ones and Connect's
/// pushes the notification extension fills in. The app reads them on a tap.
enum NoticeKeys {
    /// The recording a tap on the notice opens.
    static let recording = "recording"
    static let quietReplacement = "nvQuietReplacement"
    static let fallbackCategory = "nvTranscriptFallback"
}

/// A tap or dismissal can remove a push before the app fetches its job.
/// Separate empty files avoid a shared read-modify-write across processes.
enum TranscriptReceipts {
    private static var directory: URL {
        AppGroup.stateDirectory.appendingPathComponent("ready", isDirectory: true)
    }

    enum Kind: String { case local, remote, presented }

    static func contains(_ job: String, _ kind: Kind) -> Bool {
        guard let id = TranscriptNotice.identifier(job) else { return false }
        return FileManager.default.fileExists(atPath: directory.appendingPathComponent(id + "." + kind.rawValue).path)
    }

    @discardableResult
    static func record(_ job: String, _ kind: Kind) -> Bool {
        guard let id = TranscriptNotice.identifier(job) else { return false }
        let fm = FileManager.default
        try? fm.createDirectory(at: directory, withIntermediateDirectories: true)
        let file = directory.appendingPathComponent(id + "." + kind.rawValue)
        do {
            try Data().write(to: file, options: .withoutOverwriting)
        } catch {
            // Fail open if the group container is temporarily unavailable.
            return !fm.fileExists(atPath: file.path)
        }
        // Job IDs are time-ordered UUIDv7s. Keep all kinds for each job.
        guard let names = try? fm.contentsOfDirectory(atPath: directory.path),
              names.count > NoticeIndex.limit else { return true }
        let jobs = Dictionary(grouping: names, by: { $0.prefix(36) })
        for old in jobs.keys.sorted().dropLast(NoticeIndex.limit) {
            for name in jobs[old] ?? [] { try? fm.removeItem(at: directory.appendingPathComponent(name)) }
        }
        return true
    }
}
