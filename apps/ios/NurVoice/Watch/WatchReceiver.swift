import Foundation
import NurVoiceKit
import WatchConnectivity

/// The phone's end of the watch link. Recordings from the watch arrive as
/// file transfers and go into the same App Group inbox as shared files
/// (file first, JSON last), so the import, the queue and the upload are
/// the ones every other recording takes. The watch also gets the recorder
/// status and can start, stop and mark a recording on the phone.
final class WatchReceiver: NSObject, WCSessionDelegate, @unchecked Sendable {
    private let inbox: URL
    /// `ReceivedTakes`: what was already taken, so a take sent again is
    /// acknowledged without being imported twice.
    private let receivedURL: URL
    private let receivedLock = NSLock()
    /// Runs a command from the watch on the main actor.
    var onCommand: (@Sendable (WatchCommand) async -> Bool)?
    /// A file arrived and is in the inbox.
    var onFile: (@Sendable () -> Void)?

    init(inbox: URL, received: URL) {
        self.inbox = inbox
        receivedURL = received
    }

    func activate() {
        guard WCSession.isSupported() else { return }
        let s = WCSession.default
        s.delegate = self
        s.activate()
    }

    /// Hands the status to the watch; the system delivers only the newest.
    func send(_ status: RecorderStatus) {
        guard WCSession.isSupported() else { return }
        let s = WCSession.default
        guard s.activationState == .activated, s.isPaired, s.isWatchAppInstalled else { return }
        try? s.updateApplicationContext(status.applicationContext)
    }

    // MARK: - WCSessionDelegate

    func session(_ session: WCSession, activationDidCompleteWith activationState: WCSessionActivationState,
                 error: Error?) {}

    func sessionDidBecomeInactive(_ session: WCSession) {}

    func sessionDidDeactivate(_ session: WCSession) {
        // a different watch was paired; talk to that one from now on
        session.activate()
    }

    /// The file is deleted when this returns, so it is moved here,
    /// synchronously, before anything else. The watch deletes its copy only
    /// on the receipt sent here once the take is safe in the inbox; without
    /// one (inbox not writable, phone locked since boot) it sends it again.
    func session(_ session: WCSession, didReceive file: WCSessionFile) {
        guard let h = WatchHandover(metadata: file.metadata) else { return }
        let fm = FileManager.default
        let name = "watch-\(h.id.uuidString.lowercased())"
        // ADTS from the watch goes in as MPEG-4, like the phone's own takes
        let adts = h.mime == "audio/aac"
        var stored = h
        if adts { stored.mime = "audio/mp4" }
        let dst = inbox.appendingPathComponent("\(name).\(stored.fileExtension)")
        let meta = inbox.appendingPathComponent("\(name).json")
        receivedLock.lock()
        defer { receivedLock.unlock() }
        var received = ReceivedTakes.load(from: receivedURL)
        // sent again: still waiting in the inbox, or already imported
        if fm.fileExists(atPath: meta.path) || received.contains(h.id) {
            session.transferUserInfo(WatchAck.userInfo(for: h.id))
            return
        }
        do {
            try fm.createDirectory(at: inbox, withIntermediateDirectories: true)
            if fm.fileExists(atPath: dst.path) { try fm.removeItem(at: dst) }
            if adts {
                let raw = fm.temporaryDirectory.appendingPathComponent("\(name).aac")
                if fm.fileExists(atPath: raw.path) { try fm.removeItem(at: raw) }
                try fm.moveItem(at: file.fileURL, to: raw)
                defer { try? fm.removeItem(at: raw) }
                // packets copied, not encoded again
                try PieceAssembler.remuxADTS([raw], into: dst)
            } else {
                try fm.moveItem(at: file.fileURL, to: dst)
            }
            let entry = InboxEntry(file: dst.lastPathComponent, mime: stored.mime, title: nil,
                                   durationMs: h.durationMs, startedMs: h.startedMs, source: "watch",
                                   kind: h.kind.rawValue, markers: h.markers)
            try JSONEncoder().encode(entry).write(to: meta, options: [.atomic])
        } catch {
            // no receipt: the watch keeps its copy and sends it again
            try? fm.removeItem(at: dst)
            return
        }
        received.insert(h.id)
        try? received.save(to: receivedURL)
        session.transferUserInfo(WatchAck.userInfo(for: h.id))
        onFile?()
    }

    func session(_ session: WCSession, didReceiveMessage message: [String: Any],
                 replyHandler: @escaping ([String: Any]) -> Void) {
        guard let cmd = WatchCommand(message: message) else {
            replyHandler(["ok": false])
            return
        }
        let reply = Reply(replyHandler)
        let run = onCommand
        Task {
            let ok = await run?(cmd) ?? false
            reply.call(["ok": ok])
        }
    }

    /// Carries the reply handler into the task.
    private struct Reply: @unchecked Sendable {
        let handler: ([String: Any]) -> Void
        init(_ h: @escaping ([String: Any]) -> Void) { handler = h }
        func call(_ v: [String: Any]) { handler(v) }
    }
}
