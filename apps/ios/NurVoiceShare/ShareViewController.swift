import AVFoundation
import NurVoiceKit
import UIKit
import UniformTypeIdentifiers

/// "Share → NurVoice" for voice messages (WhatsApp `.opus`), voice memos,
/// audio and video files. The extension copies the file into the App
/// Group's inbox with a small JSON beside it and finishes; the app takes it
/// into the archive and the queue the next time it runs.
final class ShareViewController: UIViewController {
    private let label = UILabel()
    /// Larger files are not taken: the copy would fill the phone before
    /// anything looks at the content.
    static let maxBytes: Int64 = 1 << 30

    override func viewDidLoad() {
        super.viewDidLoad()
        view.backgroundColor = .systemBackground
        label.text = String(localized: "Handing over to NurVoice …")
        label.textAlignment = .center
        label.numberOfLines = 0
        label.frame = view.bounds.insetBy(dx: 24, dy: 24)
        label.autoresizingMask = [.flexibleWidth, .flexibleHeight]
        view.addSubview(label)
    }

    override func viewDidAppear(_ animated: Bool) {
        super.viewDidAppear(animated)
        Task { await handOver() }
    }

    private func handOver() async {
        let providers = (extensionContext?.inputItems as? [NSExtensionItem] ?? [])
            .flatMap { $0.attachments ?? [] }
        var count = 0
        for p in providers {
            if await copy(p) { count += 1 }
        }
        label.text = count == 0
            ? String(localized: "No audio or video file found.")
            : count == 1
            ? String(localized: "One file handed over. Open NurVoice to send it.")
            : String(localized: "\(count) files handed over. Open NurVoice to send them.")
        try? await Task.sleep(for: .seconds(count == 0 ? 2 : 1))
        extensionContext?.completeRequest(returningItems: nil)
    }

    /// Copies one attachment into the inbox. The provider's file is only
    /// valid inside the completion handler, so the copy happens there.
    private func copy(_ provider: NSItemProvider) async -> Bool {
        // Voice messages may arrive as plain data with an `.opus` name, so
        // `.data` is the fallback; the extension decides below.
        let types = [UTType.audio, UTType.movie, UTType.audiovisualContent, UTType.data]
        guard let type = types.first(where: { provider.hasItemConformingToTypeIdentifier($0.identifier) }) else {
            return false
        }
        let inbox = AppGroup.inboxDirectory
        let copied: URL? = await withCheckedContinuation { cont in
            _ = provider.loadFileRepresentation(forTypeIdentifier: type.identifier) { url, _ in
                guard let url else {
                    cont.resume(returning: nil)
                    return
                }
                // decided before anything is copied: plain data only with an
                // audio or video extension, and nothing oversized
                let known = MediaType.mime(for: url) != nil
                let size = (try? url.resourceValues(forKeys: [.fileSizeKey]).fileSize).flatMap { $0 }
                guard known || type != .data, let size, Int64(size) <= Self.maxBytes else {
                    cont.resume(returning: nil)
                    return
                }
                do {
                    try FileManager.default.createDirectory(at: inbox, withIntermediateDirectories: true)
                    // letters and digits only: the name becomes a file name of the inbox
                    let raw = url.pathExtension.lowercased()
                    let ext = raw.isEmpty || raw.count > 8 || !raw.allSatisfy({ $0.isASCII && ($0.isLetter || $0.isNumber) })
                        ? "m4a" : raw
                    let dest = inbox.appendingPathComponent("\(UUID().uuidString.lowercased()).\(ext)")
                    try FileManager.default.copyItem(at: url, to: dest)
                    cont.resume(returning: dest)
                } catch {
                    cont.resume(returning: nil)
                }
            }
        }
        guard let file = copied else { return false }
        let fallback: String? = switch type {
        case .audio: "audio/mp4"
        case .movie, .audiovisualContent: "video/mp4"
        default: nil
        }
        guard let mime = MediaType.mime(for: file) ?? fallback else {
            try? FileManager.default.removeItem(at: file)
            return false
        }
        let duration = (try? await AVURLAsset(url: file).load(.duration)).map { $0.seconds } ?? 0
        let created = (try? file.resourceValues(forKeys: [.creationDateKey]).creationDate) ?? Date()
        let entry = InboxEntry(
            file: file.lastPathComponent,
            mime: mime,
            title: provider.suggestedName,
            durationMs: duration.isFinite ? UInt64(max(0, duration) * 1000) : 0,
            startedMs: UInt64(created.timeIntervalSince1970 * 1000),
            source: "share"
        )
        do {
            // the JSON last: an entry without it is still being copied
            let json = file.deletingPathExtension().appendingPathExtension("json")
            try JSONEncoder().encode(entry).write(to: json, options: .atomic)
            return true
        } catch {
            try? FileManager.default.removeItem(at: file)
            return false
        }
    }
}
