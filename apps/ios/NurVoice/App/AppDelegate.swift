import BackgroundTasks
import NurVoiceKit
import UIKit
import UserNotifications

/// The UIKit entry points SwiftUI has no equivalent for: background
/// URLSession events, remote notifications, BGTaskScheduler.
final class AppDelegate: NSObject, UIApplicationDelegate, UNUserNotificationCenterDelegate {
    func application(_ application: UIApplication,
                     didFinishLaunchingWithOptions launchOptions: [UIApplication.LaunchOptionsKey: Any]? = nil) -> Bool {
        BackgroundScheduler.register()
        let center = UNUserNotificationCenter.current()
        center.delegate = self
        center.setNotificationCategories([UNNotificationCategory(identifier: NoticeKeys.fallbackCategory,
            actions: [], intentIdentifiers: [], options: .customDismissAction)])
        MainActor.assumeIsolated { AppModel.shared.start() }
        return true
    }

    /// The system relaunched the app for events of the transfer session.
    func application(_ application: UIApplication, handleEventsForBackgroundURLSession identifier: String,
                     completionHandler: @escaping () -> Void) {
        guard identifier == TransferService.sessionIdentifier else {
            completionHandler()
            return
        }
        MainActor.assumeIsolated {
            AppModel.shared.start()
            AppModel.shared.transfers.setBackgroundCompletion(completionHandler)
            AppModel.shared.transfers.activate()
        }
    }

    func application(_ application: UIApplication, didRegisterForRemoteNotificationsWithDeviceToken deviceToken: Data) {
        Task { @MainActor in await AppModel.shared.push.didReceive(deviceToken: deviceToken) }
    }

    func application(_ application: UIApplication, didFailToRegisterForRemoteNotificationsWithError error: Error) {
        // Push stays off; the long poll and local notices still work.
        let text = error.localizedDescription
        Task { @MainActor in AppModel.shared.push.didFail(text) }
    }

    /// A silent push from the node (through Connect): something is ready.
    func application(_ application: UIApplication, didReceiveRemoteNotification userInfo: [AnyHashable: Any],
                     fetchCompletionHandler completionHandler: @escaping (UIBackgroundFetchResult) -> Void) {
        let done = Completion(completionHandler)
        Task { @MainActor in
            let worked = await AppModel.shared.backgroundWork()
            done.call(worked ? .newData : .noData)
        }
    }

    // MARK: UNUserNotificationCenterDelegate

    nonisolated func userNotificationCenter(_ center: UNUserNotificationCenter, willPresent notification: UNNotification)
        async -> UNNotificationPresentationOptions {
        let payload = PushPayload(userInfo: notification.request.content.userInfo)
        if payload.alert == .transcriptReady, let job = TranscriptNotice.identifier(payload.job) {
            let remote = notification.request.trigger is UNPushNotificationTrigger
            guard TranscriptNotice.shouldPresent(remote: remote,
                    localDelivered: TranscriptReceipts.contains(job, .local),
                    remoteReceived: TranscriptReceipts.contains(job, .remote),
                    alreadyPresented: notification.request.content.userInfo[NoticeKeys.quietReplacement] as? Bool == true),
                  TranscriptReceipts.record(job, .presented) else { return [] }
            TranscriptReceipts.record(job, remote ? .remote : .local)
        }
        return [.banner, .sound]
    }

    nonisolated func userNotificationCenter(_ center: UNUserNotificationCenter, didReceive response: UNNotificationResponse) async {
        let info = response.notification.request.content.userInfo
        let payload = PushPayload(userInfo: info)
        if payload.alert == .transcriptReady, let job = payload.job {
            let remote = response.notification.request.trigger is UNPushNotificationTrigger
            TranscriptReceipts.record(job, remote ? .remote : .local)
            TranscriptReceipts.record(job, .presented)
        }
        guard response.actionIdentifier != UNNotificationDismissActionIdentifier else { return }
        guard let id = info[NoticeKeys.recording] as? String else { return }
        await MainActor.run { AppModel.shared.showRecording(id, job: payload.job) }
    }

    /// Carries a completion handler into a Task.
    private struct Completion: @unchecked Sendable {
        let handler: (UIBackgroundFetchResult) -> Void
        init(_ h: @escaping (UIBackgroundFetchResult) -> Void) { handler = h }
        func call(_ r: UIBackgroundFetchResult) { handler(r) }
    }
}

/// System background tasks: a processing task for uploads and sync when
/// the queue has open items, and an app refresh while the PC holds jobs
/// of this phone, so a result arrives also when no push comes. Nothing is
/// scheduled while the queue is empty, so an idle app costs nothing.
enum BackgroundScheduler {
    static let processingID = (Bundle.main.bundleIdentifier ?? "nurvoice") + ".sync"
    static let refreshID = (Bundle.main.bundleIdentifier ?? "nurvoice") + ".refresh"

    static func register() {
        for id in [processingID, refreshID] {
            BGTaskScheduler.shared.register(forTaskWithIdentifier: id, using: nil) { task in
                let ref = TaskRef(task: task)
                let work = Task { @MainActor in
                    let ok = await AppModel.shared.backgroundWork()
                    ref.task.setTaskCompleted(success: ok && !Task.isCancelled)
                    let q = AppModel.shared.queue
                    schedule(needsWork: q.contains { $0.stage.key.isOpen },
                             awaitsResult: q.contains { $0.stage == .waiting || $0.stage == .transcribing })
                }
                task.expirationHandler = { work.cancel() }
            }
        }
    }

    /// The system's task object, completed once from the main actor.
    private struct TaskRef: @unchecked Sendable { let task: BGTask }

    /// `awaitsResult`: the PC holds a job of this phone; a refresh fetches
    /// its result if the push and the long poll both missed it.
    static func schedule(needsWork: Bool, awaitsResult: Bool = false) {
        if needsWork {
            let r = BGProcessingTaskRequest(identifier: processingID)
            r.requiresNetworkConnectivity = true
            r.requiresExternalPower = false
            r.earliestBeginDate = Date(timeIntervalSinceNow: 15 * 60)
            try? BGTaskScheduler.shared.submit(r)
        } else {
            BGTaskScheduler.shared.cancel(taskRequestWithIdentifier: processingID)
        }
        if awaitsResult {
            let r = BGAppRefreshTaskRequest(identifier: refreshID)
            r.earliestBeginDate = Date(timeIntervalSinceNow: 20 * 60)
            try? BGTaskScheduler.shared.submit(r)
        } else {
            BGTaskScheduler.shared.cancel(taskRequestWithIdentifier: refreshID)
        }
    }
}
