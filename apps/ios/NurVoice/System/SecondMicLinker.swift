import Foundation
import NurVoiceKit

/// The phone as the second microphone of a conversation the PC records.
///
/// The phone records as usual (journal, pieces, crash safety), but its
/// take is not sent for transcription on its own. After each sync the
/// linker looks for the PC's conversation that overlaps the take, adds the
/// take's audio to it as a `phone` track at the offset of the two start
/// times, and purges the phone-only recording. The audio blob is the same
/// (content hash), so nothing is stored twice; sync carries the new track
/// to the PC, which lays the tracks over each other.
@MainActor
final class SecondMicLinker {
    private let box: CoreBox
    private let url: URL

    init(box: CoreBox, url: URL) {
        self.box = box
        self.url = url
    }

    /// A take was handed over to the core; remember it until it is linked.
    func remember(recording: String, startedMs: UInt64, durationMs: UInt64) {
        var p = SecondMic.Pending.read(from: url)
        p.takes.removeAll { $0.recording == recording }
        p.takes.append(.init(recording: recording, startedMs: startedMs, durationMs: durationMs, addedMs: nowMs()))
        try? p.write(to: url)
    }

    /// A take got another id from the core.
    func replace(recording old: String, with new: String) {
        var p = SecondMic.Pending.read(from: url)
        guard p.takes.contains(where: { $0.recording == old }) else { return }
        p.replace(recording: old, with: new)
        try? p.write(to: url)
    }

    var pendingCount: Int { SecondMic.Pending.read(from: url).takes.count }

    /// Links every take whose PC recording is here now. Returns how many.
    /// Takes nobody claimed for a week are transcribed on their own.
    @discardableResult
    func link() -> Int {
        guard let core = box.core else { return 0 }
        var p = SecondMic.Pending.read(from: url)
        guard !p.takes.isEmpty else { return 0 }
        for stale in p.expire(now: nowMs()) {
            _ = try? core.enqueueTranscription(recording: stale.recording, urgent: false, language: nil)
        }
        let filter = ListFilter(inboxOnly: false, project: nil, tag: nil, kind: .meeting, trash: false, limit: 200, offset: 0)
        let summaries = (try? core.recordings(filter: filter)) ?? []
        var candidates: [SecondMic.Candidate] = []
        for s in summaries {
            let source = (try? core.recording(id: s.id))?.source
            candidates.append(.init(id: s.id, startedMs: s.startedMs, durationMs: s.durationMs,
                                    source: source, isMeeting: s.kind == .meeting))
        }
        var linked = 0
        var left: [SecondMic.Pending.Take] = []
        for take in p.takes {
            let others = candidates.filter { $0.id != take.recording }
            guard let m = SecondMic.match(phoneStartMs: take.startedMs, phoneDurationMs: take.durationMs,
                                          candidates: others),
                  attach(take, to: m, core: core) else {
                left.append(take)
                continue
            }
            linked += 1
        }
        p.takes = left
        try? p.write(to: url)
        return linked
    }

    private func attach(_ take: SecondMic.Pending.Take, to m: SecondMic.Match, core: NurVoiceCore) -> Bool {
        guard let d = try? core.recording(id: take.recording) else { return false }
        // the take stays on this phone, by its mark or by the rule it was made
        // under; the PC's conversation is shared
        guard d.summary.share.shared == true else { return false }
        // already gone (purged elsewhere): nothing left to link
        let tracks = d.tracks.filter { $0.localPath != nil }
        guard !tracks.isEmpty, tracks.count == d.tracks.count else { return false }
        do {
            for t in tracks {
                guard let path = t.localPath else { continue }
                _ = try core.addAudio(recording: m.recording, path: path, mime: t.mime, role: .phone,
                                      offsetMs: m.offsetMs + t.offsetMs)
            }
            for marker in d.markers {
                let at = Int64(marker.atMs) + m.offsetMs
                if at >= 0 { _ = try core.addMarker(recording: m.recording, atMs: UInt64(at), label: marker.label) }
            }
            try core.purgeRecording(recording: take.recording)
            return true
        } catch {
            return false
        }
    }
}
