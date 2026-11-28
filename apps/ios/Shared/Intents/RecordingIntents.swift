import AppIntents
import Foundation

/// What the intents call. The app registers its recording controller at
/// launch; in the widget extension nothing is registered, and an intent
/// that would need the recorder there says so instead of doing nothing.
@MainActor
protocol RecordingCommandHandler: AnyObject {
    var isRecording: Bool { get }
    func startRecording(kind: RecordingKindIntentValue, origin: String) async throws
    func stopRecording() async throws
    func addMarker() async throws
}

@MainActor
enum RecordingCommands {
    static weak var handler: RecordingCommandHandler?

    static func require() throws -> RecordingCommandHandler {
        guard let h = handler else { throw RecordingIntentError.appNotRunning }
        return h
    }
}

enum RecordingIntentError: Error, CustomLocalizedStringResourceConvertible {
    case appNotRunning
    case notRecording

    var localizedStringResource: LocalizedStringResource {
        switch self {
        case .appNotRunning: "NurVoice could not reach the recording. Please open the app."
        case .notRecording: "No recording is running."
        }
    }
}

enum RecordingKindIntentValue: String, AppEnum {
    case memo
    case note
    case meeting

    static var typeDisplayRepresentation: TypeDisplayRepresentation { "Kind of recording" }

    static var caseDisplayRepresentations: [RecordingKindIntentValue: DisplayRepresentation] {
        [
            .memo: DisplayRepresentation(title: "Snippet", image: .init(systemName: "waveform")),
            .note: DisplayRepresentation(title: "Long note", image: .init(systemName: "note.text")),
            .meeting: DisplayRepresentation(title: "Conversation", image: .init(systemName: "person.2.wave.2")),
        ]
    }
}

/// Starts a recording. It opens the app: activating the audio session
/// from the background is refused by iOS, so the start always happens in
/// the foreground (Action button, Control Center, Siri, Shortcuts).
struct StartRecordingIntent: AppIntent {
    static var title: LocalizedStringResource { "Start recording" }
    static var description: IntentDescription {
        IntentDescription("Starts a new recording in NurVoice.")
    }
    static var openAppWhenRun: Bool { true }

    @Parameter(title: "Kind", default: .note)
    var kind: RecordingKindIntentValue

    @Parameter(title: "Started from", default: "shortcut")
    var origin: String

    init() {}

    init(kind: RecordingKindIntentValue, origin: String) {
        self.kind = kind
        self.origin = origin
    }

    @MainActor
    func perform() async throws -> some IntentResult {
        let h = try RecordingCommands.require()
        if !h.isRecording {
            try await h.startRecording(kind: kind, origin: origin)
        }
        return .result()
    }
}

/// Stops the running recording; also the stop button of the Live Activity.
/// On purpose without `authenticationPolicy`: it works on the lock screen
/// and shows nothing of the archive.
struct StopRecordingIntent: LiveActivityIntent {
    static var title: LocalizedStringResource { "Stop recording" }
    static var isDiscoverable: Bool { true }

    init() {}

    @MainActor
    func perform() async throws -> some IntentResult {
        let h = try RecordingCommands.require()
        guard h.isRecording else { throw RecordingIntentError.notRecording }
        try await h.stopRecording()
        return .result()
    }
}

/// Sets a marker at the current position; the marker button of the Live
/// Activity (lock screen included, like stopping).
struct AddMarkerIntent: LiveActivityIntent {
    static var title: LocalizedStringResource { "Set marker" }

    init() {}

    @MainActor
    func perform() async throws -> some IntentResult {
        let h = try RecordingCommands.require()
        guard h.isRecording else { throw RecordingIntentError.notRecording }
        try await h.addMarker()
        return .result()
    }
}

/// One button for the Action button and the Control Center: starts a
/// recording, or stops the running one.
struct ToggleRecordingIntent: AppIntent {
    static var title: LocalizedStringResource { "Start or stop recording" }
    static var openAppWhenRun: Bool { true }

    init() {}

    @MainActor
    func perform() async throws -> some IntentResult {
        let h = try RecordingCommands.require()
        if h.isRecording {
            try await h.stopRecording()
        } else {
            try await h.startRecording(kind: .note, origin: "action-button")
        }
        return .result()
    }
}
