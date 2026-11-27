import Foundation
import NurVoiceKit

/// Takes the files the share extension and the watch left in the App
/// Group (voice messages, voice memos, audio, video, watch recordings)
/// into the archive. The extension
/// only copies; the core is opened by the app alone, so two processes
/// never write the same SQLite file.
enum ShareInbox {
    /// Imports every complete entry and returns the new recording ids.
    static func drain(into core: NurVoiceCore, directory: URL) -> [String] {
        let fm = FileManager.default
        guard let names = try? fm.contentsOfDirectory(atPath: directory.path) else { return [] }
        var imported: [String] = []
        for name in names.sorted() where name.hasSuffix(".json") {
            let meta = directory.appendingPathComponent(name)
            guard let data = try? Data(contentsOf: meta),
                  let entry = try? JSONDecoder().decode(InboxEntry.self, from: data) else { continue }
            // a plain file name of this directory, nothing that leaves it
            guard InboxEntry.isPlainName(entry.file) else {
                try? fm.removeItem(at: meta)
                continue
            }
            let file = directory.appendingPathComponent(entry.file)
            let isLink = (try? file.resourceValues(forKeys: [.isSymbolicLinkKey]).isSymbolicLink) ?? false
            guard fm.fileExists(atPath: file.path), !isLink else {
                try? fm.removeItem(at: meta)
                continue
            }
            let key = entry.kind.flatMap(RecordingKindKey.init(rawValue:))
                ?? MediaType.kind(forMime: entry.mime, durationMs: entry.durationMs)
            let kind = RecordingKind(key)
            do {
                // the core moves the file into its audio folder and queues it
                let id = try core.importAudio(path: file.path, mime: entry.mime, kind: kind,
                                              startedMs: entry.startedMs, durationMs: entry.durationMs,
                                              title: entry.title, source: entry.source ?? "share")
                imported.append(id)
                try? fm.removeItem(at: meta)
                for at in entry.markers ?? [] {
                    _ = try? core.addMarker(recording: id, atMs: at, label: nil)
                }
            } catch {
                // stays in the inbox for the next try
            }
        }
        return imported
    }
}
