import EventKit
import Foundation
import NurVoiceKit

/// Puts the tasks of a summary into Apple Reminders.
enum RemindersExport {
    enum Failure: LocalizedError {
        case denied
        case noList

        var errorDescription: String? {
            switch self {
            case .denied: String(localized: "NurVoice may not create reminders. Allow it in Settings → Privacy & Security → Reminders.")
            case .noList: String(localized: "There is no reminders list for new entries.")
            }
        }
    }

    /// Adds each task as a reminder in the default list; returns how many.
    @discardableResult
    static func add(tasks: [String], recordingTitle: String?) async throws -> Int {
        let store = EKEventStore()
        guard try await store.requestFullAccessToReminders() else { throw Failure.denied }
        guard let list = store.defaultCalendarForNewReminders() else { throw Failure.noList }
        let items = ActionItems.clean(tasks)
        for t in items {
            let r = EKReminder(eventStore: store)
            r.title = t
            r.calendar = list
            if let title = recordingTitle, !title.isEmpty {
                r.notes = String(localized: "From NurVoice: \(title)")
            }
            try store.save(r, commit: false)
        }
        try store.commit()
        return items.count
    }
}
