import AppIntents

/// Siri phrases and the Shortcuts app entries. The Action button takes
/// any of these intents (Settings → Action Button → Shortcut / Controls).
struct NurVoiceShortcuts: AppShortcutsProvider {
    static var appShortcuts: [AppShortcut] {
        AppShortcut(
            intent: StartRecordingIntent(kind: .memo, origin: "siri"),
            phrases: [
                "Record with \(.applicationName)",
                "\(.applicationName) recording",
                "Start a recording in \(.applicationName)",
            ],
            shortTitle: "Record snippet",
            systemImageName: "mic.fill"
        )
        AppShortcut(
            intent: StartRecordingIntent(kind: .note, origin: "siri"),
            phrases: ["Long note with \(.applicationName)", "Dictate a note in \(.applicationName)"],
            shortTitle: "Long note",
            systemImageName: "note.text"
        )
        AppShortcut(
            intent: StartRecordingIntent(kind: .meeting, origin: "siri"),
            phrases: ["Record a conversation with \(.applicationName)"],
            shortTitle: "Record conversation",
            systemImageName: "person.2.wave.2"
        )
        AppShortcut(
            intent: StopRecordingIntent(),
            phrases: ["Stop \(.applicationName)", "Stop the recording in \(.applicationName)"],
            shortTitle: "Stop recording",
            systemImageName: "stop.fill"
        )
        AppShortcut(
            intent: StartRadioMicIntent(),
            phrases: ["Dictate to the PC with \(.applicationName)", "\(.applicationName) radio mic"],
            shortTitle: "Radio mic",
            systemImageName: "antenna.radiowaves.left.and.right"
        )
        AppShortcut(
            intent: StartSecondMicIntent(),
            phrases: ["\(.applicationName) as second microphone"],
            shortTitle: "Second microphone",
            systemImageName: "mic.and.signal.meter"
        )
        AppShortcut(
            intent: ToggleRecordingIntent(),
            phrases: ["Toggle \(.applicationName)"],
            shortTitle: "Recording on/off",
            systemImageName: "record.circle"
        )
    }

    static var shortcutTileColor: ShortcutTileColor { .red }
}
