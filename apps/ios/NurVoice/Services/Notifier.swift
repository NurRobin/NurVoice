import Foundation
import NurVoiceKit
import UserNotifications

/// Local notifications for what the core reports ("Transkript fertig").
/// The texts of pushes from Connect come from Localizable.strings
/// (`NV_TRANSCRIPT_READY`, ...); these are the same texts for local notices.
enum Notifier {
    /// Whether notices may show. Asks only while the user has not decided
    /// yet; iOS shows its prompt at most once, later calls just read the answer.
    @discardableResult
    static func requestPermission() async -> Bool {
        let center = UNUserNotificationCenter.current()
        switch await center.notificationSettings().authorizationStatus {
        case .notDetermined:
            return (try? await center.requestAuthorization(options: [.alert, .sound, .badge])) ?? false
        case .authorized, .provisional, .ephemeral:
            return true
        default:
            return false
        }
    }

    static func show(_ notice: Notice, job: String?, expectsPush: Bool) async {
        let center = UNUserNotificationCenter.current()
        let ready = notice.kind == .transcriptReady ? TranscriptNotice.identifier(job) : nil
        if let ready {
            let delivered = await center.deliveredNotifications().map { notification in
                var payload = PushPayload(userInfo: notification.request.content.userInfo)
                if payload.job == nil { payload.job = notification.request.identifier }
                return payload
            }
            guard TranscriptNotice.shouldPost(job: ready, received: TranscriptReceipts.contains(ready, .remote)
                                              || TranscriptReceipts.contains(ready, .local),
                                              delivered: delivered) else { return }
        }
        let content = UNMutableNotificationContent()
        switch notice.kind {
        case .transcriptReady:
            content.title = String(localized: "NV_TRANSCRIPT_READY")
            content.body = notice.title ?? String(localized: "Tap to read.")
            content.sound = .default
        case .jobFailed:
            content.title = String(localized: "NV_JOB_FAILED")
            content.body = notice.title ?? String(localized: "Details in the queue.")
        case .pairAgain:
            content.title = String(localized: "Please pair again")
            content.body = String(localized: "The PC no longer knows this phone.")
        }
        content.userInfo = [NoticeKeys.recording: notice.recording]
        content.threadIdentifier = ready ?? notice.recording
        if let ready {
            content.categoryIdentifier = NoticeKeys.fallbackCategory
            content.userInfo["nv"] = ["job": ready, "key": PushAlert.transcriptReady.rawValue]
        }
        // The direct poll can win the race with APNs. Give the service
        // extension time to cancel the fallback even if iOS suspends us.
        let trigger = ready != nil && expectsPush ? UNTimeIntervalNotificationTrigger(timeInterval: 3, repeats: false) : nil
        let identifier = ready ?? "\(notice.kind)-\(notice.recording)"
        try? await center.add(UNNotificationRequest(identifier: identifier, content: content, trigger: trigger))
        if let ready, trigger != nil, TranscriptReceipts.contains(ready, .remote) {
            center.removePendingNotificationRequests(withIdentifiers: [ready])
        }
    }
}
