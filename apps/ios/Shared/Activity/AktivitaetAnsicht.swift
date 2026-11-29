import AppIntents
import NurVoiceDesign
import SwiftUI

/// The Live Activity's faces (lock screen, Dynamic Island compact,
/// minimal, expanded). In Shared so the widget extension draws them and the
/// app's debug scene can show them for screenshots.
struct Aktivitaet {
    let kind: String
    let state: RecordingActivityAttributes.ContentState
    /// Past the stale date: nothing moved it on, the LED goes out.
    let veraltet: Bool

    var led: Led.Farbe {
        veraltet ? .aus : state.ledFarbe
    }

    var verhalten: Led.Verhalten {
        !veraltet && (state.state == "recording" || state.state == "streaming") ? .atmet : .steht
    }

    var wort: String {
        veraltet ? String(localized: "stale") : state.wort
    }

    /// Shown only where the kind changes what happens: a conversation, and
    /// the radio microphone (whose words go live to the PC).
    var art: String {
        switch kind {
        case "meeting": String(localized: "conversation")
        case RecordingActivityAttributes.radioKind: String(localized: "radio mic")
        default: ""
        }
    }

    /// Strokes of the band while it travels: sent, waiting at the PC, recognised.
    var band: Int? {
        switch state.state {
        case "uploading": 1
        case "queued": 2
        case "running": 3
        default: nil
        }
    }
}

extension RecordingActivityAttributes.ContentState {
    /// The state as the desktop's words (shown in capitals).
    var wort: String {
        switch state {
        case "recording": String(localized: "recording now")
        case "streaming": String(localized: "live at the pc")
        case "interrupted": String(localized: "interrupted")
        case "uploading": String(localized: "uploading")
        case "queued":
            position.map { $0 == 0 ? String(localized: "next in line") : String(localized: "waiting · place \($0 + 1)") }
                ?? String(localized: "waiting at the pc")
        case "running": String(localized: "transcribing …")
        case "done": String(localized: "done")
        case "failed": String(localized: "failed")
        case "cancelled": String(localized: "cancelled")
        default: "nurvoice"
        }
    }

    /// Orange while recording, yellow while waiting or working, green when
    /// done, orange for a failure, off otherwise.
    var ledFarbe: Led.Farbe {
        switch state {
        case "recording", "streaming", "failed": .signal
        case "interrupted", "uploading", "queued", "running": .gelb
        case "done": .gruen
        default: .aus
        }
    }
}

/// Running clock while recording; the recorded time while it stands.
struct AktivitaetUhr: View {
    let state: RecordingActivityAttributes.ContentState
    let groesse: AnzeigeGroesse
    var farbe: Color = T.ink

    var body: some View {
        Group {
            if state.isRecording, state.state != "interrupted", let since = state.since {
                Text(timerInterval: since...Date.distantFuture, countsDown: false)
            } else if let ms = state.recordedMs {
                Text(Duration.milliseconds(Int64(ms)), format: .time(pattern: .minuteSecond))
            } else {
                Text(verbatim: "")
            }
        }
        .font(Stil.anzeige(groesse).font)
        .monospacedDigit()
        .foregroundStyle(farbe)
        .lineLimit(1)
        .minimumScaleFactor(0.6)
    }
}

/// The level as a fixed row of bars, fading to the left. A Live Activity
/// gets no level updates, so it marks "the microphone is open", not the
/// loudness.
struct AktivitaetPegel: View {
    let anzahl: Int
    let hoehe: CGFloat
    var breite: CGFloat = 4
    var abstand: CGFloat = 3

    var body: some View {
        HStack(spacing: abstand) {
            ForEach(0..<anzahl, id: \.self) { i in
                let v = 0.3 + 0.7 * abs(sin(Double(i) * 0.9) * cos(Double(i) * 0.31))
                RoundedRectangle(cornerRadius: T.Radius.pegel)
                    .fill(T.ink.opacity(0.25 + 0.75 * Double(i) / Double(max(1, anzahl - 1))))
                    .frame(width: breite, height: max(3, hoehe * v))
            }
        }
        .frame(height: hoehe)
        .accessibilityHidden(true)
    }
}

/// MARKER and STOP (or the radio microphone's SEND) as key caps that
/// run the app intents.
struct AktivitaetTasten: View {
    let kind: String

    var body: some View {
        HStack(spacing: 14) {
            if kind == RecordingActivityAttributes.radioKind {
                Button(intent: StopRadioMicIntent()) {
                    TastenInhalt(String(localized: "send"), symbol: "paperplane.fill", breit: true)
                }
                .buttonStyle(.taste(.primary))
            } else {
                Button(intent: AddMarkerIntent()) {
                    TastenInhalt(String(localized: "marker"), breit: true)
                }
                .buttonStyle(.taste)
                Button(intent: StopRecordingIntent()) {
                    TastenInhalt(String(localized: "stop"), symbol: "stop.fill", breit: true)
                }
                .buttonStyle(.taste(.primary))
            }
        }
    }
}

/// Lock screen: LED + state · kind, the word mark, the clock in Doto with
/// the level, and the keys while recording; the band while it travels.
struct AktivitaetSperre: View {
    let a: Aktivitaet

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack(spacing: 8) {
                Zustand(a.led, [a.wort, a.art].filter { !$0.isEmpty }.joined(separator: " · "),
                        verhalten: a.verhalten, tinte: true)
                Spacer(minLength: 8)
                Text(verbatim: "nurvoice.")
                    .font(.custom(Schrift.archivo200, size: 20, relativeTo: .title3))
                    .foregroundStyle(T.ink)
                    .accessibilityHidden(true)
            }
            HStack(alignment: .center, spacing: 16) {
                AktivitaetUhr(state: a.state, groesse: .l)
                Spacer(minLength: 0)
                if a.state.isRecording && !a.veraltet {
                    AktivitaetPegel(anzahl: 22, hoehe: 34)
                } else if let b = a.band {
                    Band(fertig: b, jetzt: b)
                }
            }
            if a.state.isRecording && !a.veraltet {
                AktivitaetTasten(kind: a.kind)
            }
        }
        .padding(.horizontal, 18)
        .padding(.vertical, 16)
    }
}

/// Dynamic Island, expanded: like the lock screen, on black.
struct AktivitaetInsel: View {
    let a: Aktivitaet

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack {
                Zustand(a.led, a.wort, verhalten: a.verhalten, tinte: true)
                Spacer(minLength: 8)
                Beschriftung(a.art)
            }
            HStack(spacing: 16) {
                AktivitaetUhr(state: a.state, groesse: .l)
                Spacer(minLength: 0)
                if a.state.isRecording && !a.veraltet {
                    AktivitaetPegel(anzahl: 20, hoehe: 30)
                } else if let b = a.band {
                    Band(fertig: b, jetzt: b)
                }
            }
            if a.state.isRecording && !a.veraltet {
                AktivitaetTasten(kind: a.kind)
            }
        }
        .environment(\.colorScheme, .dark)
    }
}

/// The recorder's disc, small: the orange ring of a latched recording
/// around the record key, for the island and the minimal face.
struct ScheibenRing: View {
    let farbe: Color
    var groesse: CGFloat = 16

    var body: some View {
        ZStack {
            Circle().stroke(farbe, lineWidth: groesse * 0.14)
            Circle().fill(farbe).frame(width: groesse * 0.5, height: groesse * 0.5)
        }
        .frame(width: groesse, height: groesse)
    }
}

/// Compact leading: the disc's ring (or the LED once it stands) and a few
/// level bars while recording.
struct AktivitaetKompaktLinks: View {
    let a: Aktivitaet

    var body: some View {
        HStack(spacing: 6) {
            if a.state.isRecording && !a.veraltet {
                ScheibenRing(farbe: Led.farbe(a.led), groesse: 14)
                    .accessibilityLabel(a.wort)
            } else {
                Led(a.led, a.verhalten, wort: a.wort)
            }
            if a.state.isRecording && !a.veraltet {
                AktivitaetPegel(anzahl: 5, hoehe: 12, breite: 2, abstand: 2)
            }
        }
        .environment(\.colorScheme, .dark)
    }
}

/// Compact trailing: the clock in Doto.
struct AktivitaetKompaktRechts: View {
    let a: Aktivitaet

    var body: some View {
        AktivitaetUhr(state: a.state, groesse: .s)
            .frame(maxWidth: 52)
            .environment(\.colorScheme, .dark)
    }
}
