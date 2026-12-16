import NurVoiceKit
import UserNotifications

/// Puts the recording's title into the content-free alerts of NurVoice
/// Connect and the node ("Transcript ready: Einkaufsliste"). The push
/// carries only a key and a job id; the title comes from the notice index
/// the app keeps in the App Group, so it never passes through Apple or
/// Connect. Without an entry the alert keeps the text of the string
/// catalog. An alert without a key this app knows gets a fixed neutral
/// text: whoever holds the gateway's push key must not be able to show
/// words of their own under NurVoice's name. The core's database is never
/// opened here.
final class NotificationService: UNNotificationServiceExtension {
    private var content: UNMutableNotificationContent?
    private var deliver: ((UNNotificationContent) -> Void)?

    override func didReceive(_ request: UNNotificationRequest,
                             withContentHandler contentHandler: @escaping (UNNotificationContent) -> Void) {
        guard let c = request.content.mutableCopy() as? UNMutableNotificationContent else {
            contentHandler(request.content)
            return
        }
        content = c
        deliver = contentHandler

        let payload = PushPayload(userInfo: request.content.userInfo)
        if let alert = payload.alert {
            let entry = payload.job.flatMap { NoticeIndex.read(from: AppGroup.noticeIndexURL).lookup(job: $0) }
            c.title = alert.title(recording: entry?.title)
            c.body = alert.body
            c.threadIdentifier = TranscriptNotice.identifier(payload.job) ?? entry?.recording ?? alert.rawValue
            if alert == .transcriptReady, let job = TranscriptNotice.identifier(payload.job) {
                TranscriptReceipts.record(job)
                UNUserNotificationCenter.current().removePendingNotificationRequests(withIdentifiers: [job])
            }
            if let rec = entry?.recording {
                // the app opens this recording when the notice is tapped
                c.userInfo[NoticeKeys.recording] = rec
            }
            c.interruptionLevel = alert == .jobFailed ? .active : .passive
            c.relevanceScore = alert == .transcriptReady ? 0.8 : 0.5
        } else {
            c.title = "NurVoice"
            c.subtitle = ""
            c.body = String(localized: "New notice.")
            c.attachments = []
            c.interruptionLevel = .passive
        }
        contentHandler(c)
        content = nil
        deliver = nil
    }

    /// Out of time: deliver what there is.
    override func serviceExtensionTimeWillExpire() {
        if let c = content, let d = deliver { d(c) }
        content = nil
        deliver = nil
    }
}
