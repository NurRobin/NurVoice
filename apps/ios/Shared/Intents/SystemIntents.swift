import AppIntents
import Foundation
import NurVoiceKit

/// Widget and control kinds; the app reloads them by these names.
enum StatusWidgetKind {
    static let status = "status"
    static let recordControl = "record-control"
    static let kindControl = "record-kind-control"
}

/// The radio microphone as the intents see it; the app registers its
/// controller at launch, like ``RecordingCommands``.
@MainActor
protocol RadioMicCommandHandler: AnyObject {
    var isStreaming: Bool { get }
    func startRadioMic(origin: String) async throws
    func stopRadioMic() async throws
}

@MainActor
enum RadioMicCommands {
    static weak var handler: RadioMicCommandHandler?

    static func require() throws -> RadioMicCommandHandler {
        guard let h = handler else { throw RecordingIntentError.appNotRunning }
        return h
    }
}

// MARK: - Control Center: a toggle that shows the real state

/// The toggle's action: on starts a hands-free long note, off stops it.
struct SetRecordingIntent: SetValueIntent {
    static var title: LocalizedStringResource { "Aufnahme ein/aus" }
    static var openAppWhenRun: Bool { true }

    @Parameter(title: "Aufnahme läuft")
    var value: Bool

    init() {}

    @MainActor
    func perform() async throws -> some IntentResult {
        let h = try RecordingCommands.require()
        if value, !h.isRecording {
            try await h.startRecording(kind: .note, origin: "control")
        } else if !value, h.isRecording {
            try await h.stopRecording()
        }
        return .result()
    }
}

/// Configuration of the second control: which kind of recording it starts.
struct RecordKindControlConfiguration: ControlConfigurationIntent {
    static var title: LocalizedStringResource { "Aufnahme-Art" }

    @Parameter(title: "Art", default: .note)
    var kind: RecordingKindIntentValue

    init() {}
}

// MARK: - Radio microphone and second microphone

/// The phone as a radio microphone for the PC: what you say goes to the
/// PC's clipboard. Opens the app (the microphone needs the foreground).
struct StartRadioMicIntent: AppIntent {
    static var title: LocalizedStringResource { "Funkmikrofon für den PC" }
    static var description: IntentDescription {
        IntentDescription("Sprich ins Telefon; der Text landet in der Zwischenablage des PCs.")
    }
    static var openAppWhenRun: Bool { true }

    init() {}

    @MainActor
    func perform() async throws -> some IntentResult {
        let h = try RadioMicCommands.require()
        if h.isStreaming {
            try await h.stopRadioMic()
        } else {
            try await h.startRadioMic(origin: "shortcut")
        }
        return .result()
    }
}

/// Ends the radio microphone; the stop button of its Live Activity.
struct StopRadioMicIntent: LiveActivityIntent {
    static var title: LocalizedStringResource { "Funkmikrofon beenden" }

    init() {}

    @MainActor
    func perform() async throws -> some IntentResult {
        let h = try RadioMicCommands.require()
        guard h.isStreaming else { throw RecordingIntentError.notRecording }
        try await h.stopRadioMic()
        return .result()
    }
}

/// Records the phone's side of a conversation the PC records too. The
/// take is laid over the PC's recording once sync has brought it here.
struct StartSecondMicIntent: AppIntent {
    static var title: LocalizedStringResource { "Zweites Mikrofon fürs Gespräch" }
    static var description: IntentDescription {
        IntentDescription("Nimmt parallel zum PC auf; die Spur kommt zur Aufnahme des PCs.")
    }
    static var openAppWhenRun: Bool { true }

    init() {}

    @MainActor
    func perform() async throws -> some IntentResult {
        let h = try RecordingCommands.require()
        if !h.isRecording {
            try await h.startRecording(kind: .meeting, origin: SecondMic.origin)
        }
        return .result()
    }
}
