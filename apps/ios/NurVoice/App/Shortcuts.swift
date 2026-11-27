import AppIntents

/// Siri phrases and the Shortcuts app entries. The Action button takes
/// any of these intents (Settings → Action Button → Shortcut / Controls).
struct NurVoiceShortcuts: AppShortcutsProvider {
    static var appShortcuts: [AppShortcut] {
        AppShortcut(
            intent: StartRecordingIntent(kind: .memo, origin: "siri"),
            phrases: [
                "Nimm mit \(.applicationName) auf",
                "\(.applicationName) Aufnahme",
                "Starte eine Aufnahme in \(.applicationName)",
            ],
            shortTitle: "Schnipsel aufnehmen",
            systemImageName: "mic.fill"
        )
        AppShortcut(
            intent: StartRecordingIntent(kind: .note, origin: "siri"),
            phrases: ["Lange Notiz mit \(.applicationName)", "Diktiere eine Notiz in \(.applicationName)"],
            shortTitle: "Lange Notiz",
            systemImageName: "note.text"
        )
        AppShortcut(
            intent: StartRecordingIntent(kind: .meeting, origin: "siri"),
            phrases: ["Nimm ein Gespräch mit \(.applicationName) auf"],
            shortTitle: "Gespräch aufnehmen",
            systemImageName: "person.2.wave.2"
        )
        AppShortcut(
            intent: StopRecordingIntent(),
            phrases: ["Stopp \(.applicationName)", "Beende die Aufnahme in \(.applicationName)"],
            shortTitle: "Aufnahme beenden",
            systemImageName: "stop.fill"
        )
        AppShortcut(
            intent: StartRadioMicIntent(),
            phrases: ["Diktiere mit \(.applicationName) an den PC", "\(.applicationName) Funkmikrofon"],
            shortTitle: "Funkmikrofon",
            systemImageName: "antenna.radiowaves.left.and.right"
        )
        AppShortcut(
            intent: StartSecondMicIntent(),
            phrases: ["\(.applicationName) als zweites Mikrofon"],
            shortTitle: "Zweites Mikrofon",
            systemImageName: "mic.and.signal.meter"
        )
        AppShortcut(
            intent: ToggleRecordingIntent(),
            phrases: ["\(.applicationName) umschalten"],
            shortTitle: "Aufnahme an/aus",
            systemImageName: "record.circle"
        )
    }

    static var shortcutTileColor: ShortcutTileColor { .red }
}
