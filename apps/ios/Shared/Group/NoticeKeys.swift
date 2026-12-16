import Foundation
import NurVoiceKit

/// userInfo keys of NurVoice's notices: the app's local ones and Connect's
/// pushes the notification extension fills in. The app reads them on a tap.
enum NoticeKeys {
    /// The recording a tap on the notice opens.
    static let recording = "recording"
}

/// A tap or dismissal can remove a push before the app fetches its job.
/// Separate empty files avoid a shared read-modify-write across processes.
enum TranscriptReceipts {
    private static var directory: URL {
        AppGroup.stateDirectory.appendingPathComponent("ready", isDirectory: true)
    }

    static func contains(_ job: String) -> Bool {
        guard let id = TranscriptNotice.identifier(job) else { return false }
        return FileManager.default.fileExists(atPath: directory.appendingPathComponent(id).path)
    }

    static func record(_ job: String) {
        guard let id = TranscriptNotice.identifier(job) else { return }
        let fm = FileManager.default
        try? fm.createDirectory(at: directory, withIntermediateDirectories: true)
        try? Data().write(to: directory.appendingPathComponent(id), options: .atomic)
        // Job IDs are time-ordered UUIDv7s.
        guard let names = try? fm.contentsOfDirectory(atPath: directory.path),
              names.count > NoticeIndex.limit else { return }
        for name in names.sorted().dropLast(NoticeIndex.limit) {
            try? fm.removeItem(at: directory.appendingPathComponent(name))
        }
    }
}
