import ActivityKit
import Foundation

// An Activity is a handle the system owns; ActivityKit expects it to be updated
// and ended from any task. The SDK does not mark it Sendable, so without this
// Swift 6 refuses to pass it from the main actor into update(_:) and end(_:).
extension Activity: @retroactive @unchecked Sendable {}

/// Starts, updates and ends the Live Activity of a recording. The app
/// moves it on itself ("wartet", "wird transkribiert", "fertig").
@MainActor
final class LiveActivityController {
    private var activity: Activity<RecordingActivityAttributes>?

    var isActive: Bool { activity != nil }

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

    func start(journal: UUID, kind: String, since: Date) {
        guard ActivityAuthorizationInfo().areActivitiesEnabled else { return }
        end(state: nil)
        let attributes = RecordingActivityAttributes(kind: kind, journal: journal.uuidString)
        let state = RecordingActivityAttributes.ContentState.recording(since: since, markers: 0)
        do {
            activity = try Activity.request(
                attributes: attributes,
                content: ActivityContent(state: state, staleDate: Self.veraltet(state)),
                pushType: nil
            )
        } catch {
            activity = nil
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
