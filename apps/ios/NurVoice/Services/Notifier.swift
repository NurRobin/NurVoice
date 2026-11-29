import Foundation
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

    static func show(_ notice: Notice) async {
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
        content.threadIdentifier = notice.recording
        let request = UNNotificationRequest(identifier: "\(notice.kind)-\(notice.recording)", content: content, trigger: nil)
        try? await UNUserNotificationCenter.current().add(request)
    }
}
