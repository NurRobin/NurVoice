import Foundation
import NurVoiceKit
import Observation
import WatchConnectivity

/// The watch's end of the link to the phone: takes go as file transfers
/// (the system queues them and delivers in the background when the phone
/// comes in reach), the phone's recorder status comes as application
/// context, and start/stop/marker go to the phone as messages when it is
/// reachable.
@MainActor
@Observable
final class WatchLink: NSObject {
    private(set) var phoneStatus: RecorderStatus = .idle
    private(set) var reachable = false
    /// Takes still on the watch (not yet confirmed by the phone).
    private(set) var waiting = 0

    @ObservationIgnored private let delegate = Delegate()
    /// Takes whose transfer finished in this run and that wait for the
    /// phone's receipt; not sent again until the next launch.
    @ObservationIgnored private var delivered: Set<String> = []
    /// File name of the take being recorded: never sent from here.
    @ObservationIgnored var activeTake: String?

    /// Takes in the outbox: ADTS, and MPEG-4 from earlier builds.
    private static let takeExtensions: Set<String> = ["aac", "m4a"]

    override init() {
        super.init()
        delegate.owner = self
    }

    func activate() {
        guard WCSession.isSupported() else { return }
        WCSession.default.delegate = delegate
        WCSession.default.activate()
        recount()
    }

    /// The metadata beside the take, so it can be sent after a restart.
    /// Written at the start of a recording (duration 0 until it ends).
    func writeMetadata(for file: URL, handover: WatchHandover) {
        if let data = try? JSONSerialization.data(withJSONObject: handover.metadata) {
            try? data.write(to: Self.metadataURL(for: file), options: [.atomic])
        }
    }

    func send(file: URL, handover: WatchHandover) {
        writeMetadata(for: file, handover: handover)
        WCSession.default.transferFile(file, metadata: handover.metadata)
        recount()
    }

    private static func metadataURL(for take: URL) -> URL {
        take.deletingPathExtension().appendingPathExtension("json")
    }

    private static func handover(at meta: URL) -> WatchHandover? {
        guard let data = try? Data(contentsOf: meta),
              let dict = try? JSONSerialization.jsonObject(with: data) as? [String: Any] else { return nil }
        return WatchHandover(metadata: dict)
    }

    /// Sends a command to the phone; false when it is not reachable.
    func command(_ c: WatchCommand) async -> Bool {
        let s = WCSession.default
        guard s.activationState == .activated, s.isReachable else { return false }
        return await withCheckedContinuation { cont in
            s.sendMessage(c.message, replyHandler: { reply in
                cont.resume(returning: reply["ok"] as? Bool ?? false)
            }, errorHandler: { _ in
                cont.resume(returning: false)
            })
        }
    }

    fileprivate func recount() {
        // takes the phone has confirmed are removed in acknowledged(_:)
        let files = (try? FileManager.default.contentsOfDirectory(atPath: WatchRecorder.outbox.path)) ?? []
        waiting = files.filter { Self.takeExtensions.contains(($0 as NSString).pathExtension) }.count
        reachable = WCSession.default.isReachable
    }

    fileprivate func received(context: [String: Any]) {
        if let s = RecorderStatus(applicationContext: context) { phoneStatus = s }
    }

    /// WCSession calls its delegate on a background queue.
    private final class Delegate: NSObject, WCSessionDelegate, @unchecked Sendable {
        weak var owner: WatchLink?

        func session(_ session: WCSession, activationDidCompleteWith activationState: WCSessionActivationState,
                     error: Error?) {
            let ctx = Context(session.receivedApplicationContext)
            Task { @MainActor [weak owner] in
                owner?.received(context: ctx.value)
                owner?.recount()
                // transfers left over from an earlier run are still queued
                // by the system; files without one are sent again
                owner?.resendOrphans()
            }
        }

        func session(_ session: WCSession, didReceiveApplicationContext applicationContext: [String: Any]) {
            let ctx = Context(applicationContext)
            Task { @MainActor [weak owner] in owner?.received(context: ctx.value) }
        }

        func sessionReachabilityDidChange(_ session: WCSession) {
            let reachable = session.isReachable
            Task { @MainActor [weak owner] in
                owner?.recount()
                if reachable { owner?.resendOrphans() }
            }
        }

        /// The take reached the phone's system, not yet the app: the copy
        /// stays until the app's receipt (`didReceiveUserInfo`). A failed
        /// transfer is sent again when the phone is next in reach.
        func session(_ session: WCSession, didFinish fileTransfer: WCSessionFileTransfer, error: Error?) {
            let name = fileTransfer.file.fileURL.lastPathComponent
            let ok = error == nil
            Task { @MainActor [weak owner] in
                if ok { owner?.delivered.insert(name) }
                owner?.recount()
            }
        }

        func session(_ session: WCSession, didReceiveUserInfo userInfo: [String: Any]) {
            guard let id = WatchAck.id(in: userInfo) else { return }
            Task { @MainActor [weak owner] in owner?.acknowledged(id) }
        }
    }

    /// Property lists cross into the main-actor task.
    private struct Context: @unchecked Sendable {
        let value: [String: Any]
        init(_ v: [String: Any]) { value = v }
    }

    /// The phone app has the take: now the watch's copy can go.
    fileprivate func acknowledged(_ id: UUID) {
        let fm = FileManager.default
        let files = (try? fm.contentsOfDirectory(at: WatchRecorder.outbox, includingPropertiesForKeys: nil)) ?? []
        for meta in files where meta.pathExtension == "json" {
            guard Self.handover(at: meta)?.id == id else { continue }
            for ext in Self.takeExtensions {
                let take = meta.deletingPathExtension().appendingPathExtension(ext)
                try? fm.removeItem(at: take)
                delivered.remove(take.lastPathComponent)
            }
            try? fm.removeItem(at: meta)
        }
        recount()
    }

    /// Sends the takes no transfer carries: failed ones, and takes cut off
    /// by a crash or a kill while recording (duration still 0), which are
    /// trimmed to their complete frames and get their duration from the
    /// file. What cannot be sent (no frame, no metadata) is deleted.
    fileprivate func resendOrphans() {
        let s = WCSession.default
        guard s.activationState == .activated else { return }
        let fm = FileManager.default
        let queued = Set(s.outstandingFileTransfers.map { $0.file.fileURL.lastPathComponent })
        let files = (try? fm.contentsOfDirectory(at: WatchRecorder.outbox, includingPropertiesForKeys: nil)) ?? []
        for f in files where Self.takeExtensions.contains(f.pathExtension) {
            let name = f.lastPathComponent
            guard name != activeTake, !queued.contains(name), !delivered.contains(name) else { continue }
            let meta = Self.metadataURL(for: f)
            guard var h = Self.handover(at: meta) else {
                try? fm.removeItem(at: f)
                try? fm.removeItem(at: meta)
                continue
            }
            if h.durationMs == 0 {
                guard f.pathExtension == "aac", let p = try? ADTS.trim(fileAt: f), p.frames > 0 else {
                    try? fm.removeItem(at: f)
                    try? fm.removeItem(at: meta)
                    continue
                }
                h.durationMs = max(1, p.durationMs)
                writeMetadata(for: f, handover: h)
            }
            s.transferFile(f, metadata: h.metadata)
        }
        recount()
    }
}
