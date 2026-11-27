import Foundation
import NurVoiceKit
import WidgetKit

/// Tells the world outside the app what the recorder and the queue are
/// doing: writes the status file for widgets and controls, asks WidgetKit
/// to reload them, hands the status to the watch, and keeps the notice
/// index (job → recording title) for the notification service extension.
///
/// It only runs when something changed (recorder state, queue reload);
/// nothing here wakes up by itself.
@MainActor
final class StatusPublisher {
    private var last: RecorderStatus?
    /// Gets each new status (the watch link sends it on).
    var onChange: ((RecorderStatus) -> Void)?

    func publish(recorder: RecordingController, queue: [QueueItem], recordings: [RecordingSummary],
                 pc: (name: String, erreichbar: Bool)?) {
        var s = RecorderStatus(pcName: pc?.name, pcReachable: pc?.erreichbar, updatedMs: nowMs())
        if let j = recorder.journal, recorder.isRecording {
            s.recording = true
            s.interrupted = recorder.isInterrupted
            s.kind = j.kind
            s.clockStartMs = nowMs() - recorder.recordedMs()
        }
        let open = queue.filter { $0.stage.key.isOpen }
        s.openItems = open.count
        if let newest = queue.max(by: { $0.updatedMs < $1.updatedMs }) {
            s.latest = newest.stage.key.title
        }
        updateNoticeIndex(queue: open, recordings: recordings)

        var cmp = s
        cmp.updatedMs = last?.updatedMs ?? 0
        guard cmp != last else { return }
        last = s
        do {
            if try s.write(to: AppGroup.recorderStatusURL) {
                WidgetCenter.shared.reloadTimelines(ofKind: StatusWidgetKind.status)
                ControlCenterReload.recordControls()
            }
        } catch {
            // widgets keep their last state; the app itself is unaffected
        }
        onChange?(s)
    }

    /// Open jobs and their titles, so a push about a job can name the
    /// recording on the lock screen without the title leaving the phone.
    private func updateNoticeIndex(queue: [QueueItem], recordings: [RecordingSummary]) {
        let withJobs = queue.filter { !$0.job.isEmpty }
        guard !withJobs.isEmpty else { return }
        var index = NoticeIndex.read(from: AppGroup.noticeIndexURL)
        let before = index
        let titles = Dictionary(recordings.map { ($0.id, $0.displayTitle) }, uniquingKeysWith: { a, _ in a })
        for item in withJobs where index.lookup(job: item.job)?.recording != item.recording
            || index.lookup(job: item.job)?.title != titles[item.recording] {
            index.record(.init(job: item.job, recording: item.recording, title: titles[item.recording],
                               addedMs: item.createdMs))
        }
        if index != before {
            try? index.write(to: AppGroup.noticeIndexURL)
        }
    }
}

/// Reloads the Control Center controls that show the recorder.
enum ControlCenterReload {
    static func recordControls() {
        ControlCenter.shared.reloadControls(ofKind: StatusWidgetKind.recordControl)
        ControlCenter.shared.reloadControls(ofKind: StatusWidgetKind.kindControl)
    }
}
