import ActivityKit
import AppIntents
import NurVoiceDesign
import NurVoiceKit
import SwiftUI
import WidgetKit

@main
struct NurVoiceWidgets: WidgetBundle {
    var body: some Widget {
        RecordWidget()
        StatusWidget()
        RecordControl()
        RecordKindControl()
        RecordingLiveActivity()
    }
}

// MARK: - Lock screen and home screen

/// Lock screen (and home screen) button: opens the app straight into a
/// recording. Accessory widgets cannot run an intent themselves, so the tap
/// goes through a link the app handles (`nurvoice://record`); it carries
/// the app's widget key, without which the link only opens the app.
struct RecordWidget: Widget {
    var body: some WidgetConfiguration {
        StaticConfiguration(kind: "record", provider: StaticProvider()) { _ in
            RecordWidgetView()
                .containerBackground(T.paper, for: .widget)
        }
        .configurationDisplayName("Record")
        .description("Record a long note")
        .supportedFamilies([.accessoryCircular, .accessoryRectangular, .systemSmall])
    }
}

struct StaticProvider: TimelineProvider {
    struct Entry: TimelineEntry { let date: Date }

    func placeholder(in context: Context) -> Entry { Entry(date: .now) }
    func getSnapshot(in context: Context, completion: @escaping (Entry) -> Void) { completion(Entry(date: .now)) }
    func getTimeline(in context: Context, completion: @escaping (Timeline<Entry>) -> Void) {
        // A static button: one entry, never refreshed.
        completion(Timeline(entries: [Entry(date: .now)], policy: .never))
    }
}

// MARK: - Control Center / Action button

/// A toggle for Control Center, the lock screen and the Action button. It
/// shows whether a recording runs (from the status file the app writes and
/// reloads on every change) and starts or stops one.
struct RecordControl: ControlWidget {
    var body: some ControlWidgetConfiguration {
        StaticControlConfiguration(kind: StatusWidgetKind.recordControl, provider: RecorderValueProvider()) { recording in
            ControlWidgetToggle("Recording", isOn: recording, action: SetRecordingIntent()) { on in
                Label(on ? "Running" : "Record", systemImage: on ? "stop.fill" : "mic.fill")
            }
            .tint(T.signal)
        }
        .displayName("NurVoice recording")
        .description("Recording on/off")
    }
}

/// Whether a recording runs, from the status file the app writes. Here and
/// not in Shared: `ControlValueProvider` is WidgetKit, which the app's own
/// copy of the Shared sources does not import.
struct RecorderValueProvider: ControlValueProvider {
    var previewValue: Bool { false }

    func currentValue() async throws -> Bool {
        RecorderStatus.read(from: AppGroup.recorderStatusURL).recording
    }
}

/// A button for one kind of recording, chosen when the control is added
/// (snippet, long note, conversation).
struct RecordKindControl: ControlWidget {
    var body: some ControlWidgetConfiguration {
        AppIntentControlConfiguration(kind: StatusWidgetKind.kindControl,
                                      intent: RecordKindControlConfiguration.self) { config in
            ControlWidgetButton(action: StartRecordingIntent(kind: config.kind, origin: "control")) {
                Label(config.kind.title, systemImage: config.kind.systemImage)
            }
        }
        .displayName("NurVoice kind")
        .description("Recording of one kind")
        .promptsForUserConfiguration()
    }
}

extension RecordingKindIntentValue {
    var title: String {
        switch self {
        case .memo: String(localized: "Snippet")
        case .note: String(localized: "Long note")
        case .meeting: String(localized: "Conversation")
        }
    }

    var systemImage: String {
        switch self {
        case .memo: "waveform"
        case .note: "note.text"
        case .meeting: "person.2.wave.2"
        }
    }
}

// MARK: - Status (home screen, lock screen)

/// Recorder and queue at a glance: the running recording with its clock,
/// or how many recordings are still on their way to the PC. The app
/// reloads it when something changes; the timeline never refreshes itself.
struct StatusWidget: Widget {
    var body: some WidgetConfiguration {
        StaticConfiguration(kind: StatusWidgetKind.status, provider: StatusProvider()) { entry in
            StatusWidgetView(status: entry.status)
                .containerBackground(T.paper, for: .widget)
        }
        .configurationDisplayName("NurVoice status")
        .description("Recording, on the way, PC")
        .supportedFamilies([.systemSmall, .systemMedium, .accessoryRectangular, .accessoryInline])
    }
}

struct StatusProvider: TimelineProvider {
    struct Entry: TimelineEntry {
        let date: Date
        let status: RecorderStatus
    }

    func placeholder(in context: Context) -> Entry { Entry(date: .now, status: .idle) }

    func getSnapshot(in context: Context, completion: @escaping (Entry) -> Void) {
        completion(Entry(date: .now, status: RecorderStatus.read(from: AppGroup.recorderStatusURL)))
    }

    func getTimeline(in context: Context, completion: @escaping (Timeline<Entry>) -> Void) {
        let s = RecorderStatus.read(from: AppGroup.recorderStatusURL)
        completion(Timeline(entries: [Entry(date: .now, status: s)], policy: .never))
    }
}

// MARK: - Live Activity

/// The recording's Live Activity on paper, and the Dynamic Island: the
/// recorder's disc ring (the LED once it stands) and a few level bars
/// left, the Doto clock right; minimal only the ring or LED. Tapping opens the app (the recording while it runs,
/// "status." afterwards).
struct RecordingLiveActivity: Widget {
    var body: some WidgetConfiguration {
        ActivityConfiguration(for: RecordingActivityAttributes.self) { context in
            let a = Aktivitaet(kind: context.attributes.kind, state: context.state, veraltet: context.isStale)
            AktivitaetSperre(a: a)
                .activityBackgroundTint(T.paper)
                .activitySystemActionForegroundColor(T.ink)
                .widgetURL(Self.ziel(a))
        } dynamicIsland: { context in
            let a = Aktivitaet(kind: context.attributes.kind, state: context.state, veraltet: context.isStale)
            return DynamicIsland {
                DynamicIslandExpandedRegion(.bottom) {
                    AktivitaetInsel(a: a)
                        .padding(.horizontal, 8)
                        .padding(.bottom, 6)
                }
            } compactLeading: {
                AktivitaetKompaktLinks(a: a).padding(.leading, 4)
            } compactTrailing: {
                AktivitaetKompaktRechts(a: a)
            } minimal: {
                if a.state.isRecording && !a.veraltet {
                    ScheibenRing(farbe: Led.farbe(a.led), groesse: 14).accessibilityLabel(a.wort)
                } else {
                    Led(a.led, a.verhalten, wort: a.wort)
                }
            }
            .widgetURL(Self.ziel(a))
            .keylineTint(Led.farbe(a.led))
        }
    }

    static func ziel(_ a: Aktivitaet) -> URL? {
        URL(string: a.state.isRecording ? "nurvoice://open" : "nurvoice://queue")
    }
}
