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
    private var pending: Delivery?

    override func didReceive(_ request: UNNotificationRequest,
                             withContentHandler contentHandler: @escaping (UNNotificationContent) -> Void) {
        guard let c = request.content.mutableCopy() as? UNMutableNotificationContent else {
            contentHandler(request.content)
            return
        }
        let delivery = Delivery(c, contentHandler)

        let payload = PushPayload(userInfo: request.content.userInfo)
        if let alert = payload.alert {
            let entry = payload.job.flatMap { NoticeIndex.read(from: AppGroup.noticeIndexURL).lookup(job: $0) }
            c.title = alert.title(recording: entry?.title)
            c.body = alert.body
            c.threadIdentifier = TranscriptNotice.identifier(payload.job) ?? entry?.recording ?? alert.rawValue
            if let rec = entry?.recording {
                // the app opens this recording when the notice is tapped
                c.userInfo[NoticeKeys.recording] = rec
            }
            c.interruptionLevel = alert == .jobFailed ? .active : .passive
            c.relevanceScore = alert == .transcriptReady ? 0.8 : 0.5
            if alert == .transcriptReady, let job = TranscriptNotice.identifier(payload.job) {
                let previous = !TranscriptReceipts.record(job, .remote)
                let center = UNUserNotificationCenter.current()
                center.removePendingNotificationRequests(withIdentifiers: [job])
                if TranscriptNotice.quietReplacement(localDelivered: TranscriptReceipts.contains(job, .local),
                                                     previousPush: previous) {
                    delivery.finish(quiet: true)
                    return
                }
                pending = delivery
                // Background delivery does not call the app's willPresent.
                center.getDeliveredNotifications { notices in
                    if notices.contains(where: { $0.request.identifier == job && !($0.request.trigger is UNPushNotificationTrigger) }) {
                        TranscriptReceipts.record(job, .local)
                    }
                    delivery.finish(quiet: TranscriptReceipts.contains(job, .local))
                }
                return
            }
        } else {
            c.title = "NurVoice"
            c.subtitle = ""
            c.body = String(localized: "New notice.")
            c.attachments = []
            c.interruptionLevel = .passive
        }
        delivery.finish()
    }

    override func serviceExtensionTimeWillExpire() {
        pending?.finish()
    }
}

/// The delivered-notifications lookup and the extension deadline can race.
private final class Delivery: @unchecked Sendable {
    private let lock = NSLock()
    private let content: UNMutableNotificationContent
    private var handler: ((UNNotificationContent) -> Void)?

    init(_ content: UNMutableNotificationContent, _ handler: @escaping (UNNotificationContent) -> Void) {
        self.content = content
        self.handler = handler
    }

    func finish(quiet: Bool = false) {
        let deliver = lock.withLock {
            defer { handler = nil }
            return handler
        }
        guard let deliver else { return }
        if quiet {
            content.sound = nil
            content.interruptionLevel = .passive
            content.userInfo[NoticeKeys.quietReplacement] = true
        }
        deliver(content)
    }
}
