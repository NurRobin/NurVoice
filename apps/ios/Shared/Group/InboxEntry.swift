import Foundation

/// What the share extension writes next to an imported file
/// (`<uuid>.json` beside `<uuid>.<ext>`). The JSON is written last, so a
/// file without one is still being copied.
struct InboxEntry: Codable, Sendable {
    var file: String
    var mime: String
    var title: String?
    var durationMs: UInt64
    var startedMs: UInt64
    /// Where it came from (`share`, `watch`), stored as the recording's source.
    var source: String?
    /// `memo`, `note` or `meeting` when the sender knows (the watch); else
    /// the app guesses from type and length.
    var kind: String? = nil
    /// Markers set while recording, ms from the start.
    var markers: [UInt64]? = nil

    /// Whether `name` is a single path component (no separator, not `.`
    /// or `..`), as the writers of the inbox produce it.
    static func isPlainName(_ name: String) -> Bool {
        !name.isEmpty && name != "." && name != ".."
            && !name.contains("/") && !name.contains("\\") && !name.contains("\0")
    }
}
