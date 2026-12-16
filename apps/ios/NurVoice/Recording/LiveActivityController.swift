import ActivityKit
import Foundation
import NurVoiceKit

// An Activity is a handle the system owns; ActivityKit expects it to be updated
// and ended from any task. The SDK does not mark it Sendable, so without this
// Swift 6 refuses to pass it from the main actor into update(_:) and end(_:).
extension Activity: @retroactive @unchecked Sendable {}

/// Connect can end the activity while the app sleeps. Local updates
/// also work without push or when the result beats APNs.
@MainActor
final class LiveActivityController {
    private var activity: Activity<RecordingActivityAttributes>?

    var journal: String? { activity?.attributes.journal }
    var recording: String?
    private var tokens: Task<Void, Never>?
    private var binding: Task<Void, Never>?
    private static var gateways = ActivityBinding()
    private var desired: URLRequest?
    private var token: Data?
    private var jobs: [String] = []
    private var settings: AppSettings?

    /// The token can arrive before the job IDs, after them, or rotate.
    func bind(jobs: [String], settings: AppSettings) {
        guard activity != nil, tokens != nil else { return }
        self.jobs = jobs
        self.settings = settings
        sendBinding()
    }

    private func sendBinding() {
        guard let settings, let token = token ?? activity?.pushToken else { return }
        let next = Connect.activityRequest(settings: settings, token: token, jobs: jobs)
        guard next != desired || next?.httpBody != desired?.httpBody else { return }
        binding?.cancel()
        desired = next
        guard let next, let endpoint = next.url, Self.gateways.supports(endpoint) else { return }
        binding = Task { [weak self] in
            var attempt = 0
            let deadline = ContinuousClock.now + .seconds(8 * 3600)
            while !Task.isCancelled, self != nil, Self.gateways.supports(endpoint), ContinuousClock.now < deadline {
                let background = HintergrundAufgabe()
                background.beginne(name: "activity")
                let result = try? await URLSession.shared.data(for: next, delegate: NoRedirect())
                background.beende()
                guard !Task.isCancelled else { return }
                let http = result?.1 as? HTTPURLResponse
                let unknownHandle = http?.statusCode == 404 && result.flatMap { APIErrorBody.parse($0.0) }?.param == "handle"
                switch Self.gateways.response(endpoint: endpoint, status: http?.statusCode, unknownHandle: unknownHandle,
                                              retryAfter: http?.value(forHTTPHeaderField: "Retry-After"), attempt: attempt) {
                case .bound:
                    self?.binding = nil
                    return
                case .unsupported:
                    self?.binding = nil
                    self?.desired = nil
                    return
                case .retry(let delay):
                    attempt += 1
                    try? await Task.sleep(until: min(deadline, .now + .seconds(delay)), clock: .continuous)
                }
            }
        }
    }

    /// Ends the activities an earlier run of the app left (it was killed
    /// or crashed while one showed). No controller of this run knows them,
    /// so they would stay on the lock screen until the system's limit.
    /// Called once at launch, before this run starts any.
    static func endOrphans() {
        let orphans = Activity<RecordingActivityAttributes>.activities
            .filter { $0.activityState == .active || $0.activityState == .stale }
        guard !orphans.isEmpty else { return }
        Task {
            for a in orphans { await a.end(nil, dismissalPolicy: .immediate) }
        }
    }

    func start(journal: UUID, kind: String, since: Date, push: Bool = false) {
        end(state: nil)
        guard ActivityAuthorizationInfo().areActivitiesEnabled else { return }
        let attributes = RecordingActivityAttributes(kind: kind, journal: journal.uuidString)
        let state = RecordingActivityAttributes.ContentState.recording(since: since, markers: 0)
        let content = ActivityContent(state: state, staleDate: Self.veraltet(state))
        if push, let a = try? Activity.request(attributes: attributes, content: content, pushType: .token) {
            activity = a
            tokens = Task { [weak self] in
                for await token in a.pushTokenUpdates {
                    guard !Task.isCancelled, self?.activity?.id == a.id else { return }
                    self?.token = token
                    self?.sendBinding()
                }
            }
        } else {
            activity = try? Activity.request(attributes: attributes, content: content, pushType: nil)
        }
    }

    func update(_ state: RecordingActivityAttributes.ContentState) {
        guard let a = activity else { return }
        Task { await a.update(ActivityContent(state: state, staleDate: Self.veraltet(state))) }
    }

    /// When the shown state is out of date if nothing moved it on: a
    /// recording is refreshed by every mark and interruption, the waiting
    /// states by the queue. The lock screen then shows the LED off.
    static func veraltet(_ state: RecordingActivityAttributes.ContentState) -> Date {
        .now + (state.isRecording ? 8 * 3600 : 30 * 60)
    }

    /// Ends the activity; with a final state it stays on the lock screen
    /// for a while, without one it goes at once.
    func end(state: RecordingActivityAttributes.ContentState?) {
        guard let a = activity else { return }
        activity = nil
        recording = nil
        tokens?.cancel()
        tokens = nil
        binding?.cancel()
        binding = nil
        desired = nil
        token = nil
        settings = nil
        jobs = []
        Task {
            if let state {
                await a.end(ActivityContent(state: state, staleDate: nil),
                            dismissalPolicy: .after(.now + (state.state == "done" ? 2 * 60 : 15 * 60)))
            } else {
                await a.end(nil, dismissalPolicy: .immediate)
            }
        }
    }
}

/// A redirect must not forward the POST with the device's credentials.
private final class NoRedirect: NSObject, URLSessionTaskDelegate {
    func urlSession(_ session: URLSession, task: URLSessionTask,
                    willPerformHTTPRedirection response: HTTPURLResponse,
                    newRequest request: URLRequest) async -> URLRequest? { nil }
}
