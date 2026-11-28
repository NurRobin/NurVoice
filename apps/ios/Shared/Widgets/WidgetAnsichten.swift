import NurVoiceDesign
import NurVoiceKit
import SwiftUI
import WidgetKit

// The widgets' faces. In Shared so the widget extension draws them and the
// app's debug scene can show them for screenshots.

struct RecordWidgetView: View {
    /// Set by the app's screenshot scene, which has no widget family.
    var familie: WidgetFamily?
    @Environment(\.widgetFamily) private var umgebung

    var body: some View {
        switch familie ?? umgebung {
        case .accessoryCircular:
            ZStack {
                AccessoryWidgetBackground()
                Image(systemName: "mic").font(.title2.weight(.light))
            }
            .widgetURL(AppGroup.recordURL(kind: "note"))
            .accessibilityLabel("Record with NurVoice")
        case .accessoryRectangular:
            VStack(alignment: .leading, spacing: 2) {
                HStack(spacing: 6) {
                    Circle().frame(width: 8, height: 8)
                    Text("record").font(Stil.label.font).tracking(Stil.label.tracking).textCase(.uppercase)
                }
                Text("long note").font(Stil.klein.font)
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .widgetURL(AppGroup.recordURL(kind: "note"))
            .accessibilityElement(children: .combine)
        default:
            // systemSmall has a single tap target: `Link` does nothing there,
            // only `widgetURL` does. Other kinds are in the kind control.
            VStack(alignment: .leading, spacing: 0) {
                HStack {
                    Text(verbatim: "nurvoice.")
                        .font(.custom(Schrift.archivo200, size: 20, relativeTo: .title3))
                        .foregroundStyle(T.ink)
                    Spacer()
                    Led(.aus)
                }
                Spacer(minLength: 8)
                TastenInhalt(String(localized: "record"), unter: String(localized: "long note"), led: Led(.aus), breit: true)
                    .foregroundStyle(T.onSignal)
                    .background(T.signal, in: RoundedRectangle(cornerRadius: T.Radius.taste))
                    .overlay(RoundedRectangle(cornerRadius: T.Radius.taste).strokeBorder(T.ink, lineWidth: 1))
                    .padding(.bottom, 3)
                    .background(alignment: .bottom) {
                        RoundedRectangle(cornerRadius: T.Radius.taste).fill(T.ink).padding(.top, 3)
                    }
            }
            .widgetURL(AppGroup.recordURL(kind: "note"))
            .accessibilityElement(children: .ignore)
            .accessibilityLabel("Record a long note with NurVoice")
        }
    }
}

struct StatusWidgetView: View {
    let status: RecorderStatus
    /// Set by the app's screenshot scene, which has no widget family.
    var familie: WidgetFamily?
    @Environment(\.widgetFamily) private var umgebung

    private var clockStart: Date? {
        status.clockStartMs.map { Date(timeIntervalSince1970: Double($0) / 1000) }
    }

    private var unterwegs: String {
        status.openItems == 0 ? String(localized: "all set") : String(localized: "\(status.openItems) on the way")
    }

    private var pcZeile: String {
        guard status.pcName != nil else { return String(localized: "no pc paired") }
        return status.pcReachable == true ? String(localized: "pc reachable") : String(localized: "pc not reachable")
    }

    private var led: Led.Farbe {
        if status.recording { return status.interrupted ? .gelb : .signal }
        if status.pcName == nil { return .aus }
        return status.pcReachable == true ? .gruen : .gelb
    }

    var body: some View {
        switch familie ?? umgebung {
        case .accessoryInline:
            if status.recording, let since = clockStart {
                Text(timerInterval: since...Date.distantFuture, countsDown: false)
            } else {
                Text(unterwegs)
            }
        case .accessoryRectangular:
            // system-vibrant on the lock screen: shapes and type, no colour
            VStack(alignment: .leading, spacing: 2) {
                HStack(spacing: 6) {
                    Circle().frame(width: 8, height: 8)
                    Text(status.recording ? (status.interrupted ? String(localized: "interrupted") : String(localized: "recording now")) : unterwegs)
                        .font(Stil.label.font).tracking(Stil.label.tracking).textCase(.uppercase)
                }
                if status.recording, let since = clockStart, !status.interrupted {
                    Text(timerInterval: since...Date.distantFuture, countsDown: false)
                        .font(Stil.anzeige(.s).font).monospacedDigit()
                } else {
                    Text(pcZeile).font(Stil.klein.font)
                }
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .accessibilityElement(children: .combine)
            .widgetURL(URL(string: "nurvoice://queue"))
        case .systemMedium:
            HStack(alignment: .top, spacing: 16) {
                VStack(alignment: .leading, spacing: 6) {
                    kopf
                    Spacer(minLength: 4)
                    uhrOderStand
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                if !status.recording {
                    VStack(alignment: .leading, spacing: 0) {
                        // a tap is hands-free: solo latches as a long note; a snippet needs a held key
                        ForEach([RecordingKindKey.note, .meeting]) { kind in
                            Link(destination: AppGroup.recordURL(kind: kind.rawValue)) {
                                HStack(spacing: 8) {
                                    Led(.ring)
                                    Text(kind.title.lowercased()).font(Stil.klein.font).foregroundStyle(T.ink)
                                    Spacer(minLength: 0)
                                }
                                .frame(maxHeight: .infinity)
                                .overlay(alignment: .bottom) { Linie() }
                            }
                        }
                    }
                    .frame(width: 140)
                }
            }
            .widgetURL(URL(string: status.recording ? "nurvoice://open" : "nurvoice://queue"))
        default:
            VStack(alignment: .leading, spacing: 6) {
                kopf
                Spacer(minLength: 4)
                uhrOderStand
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .widgetURL(URL(string: status.recording ? "nurvoice://open" : "nurvoice://queue"))
        }
    }

    private var kopf: some View {
        HStack {
            Text(verbatim: "nurvoice.")
                .font(.custom(Schrift.archivo200, size: 20, relativeTo: .title3))
                .foregroundStyle(T.ink)
            Spacer(minLength: 4)
            Led(led, status.recording && !status.interrupted ? .atmet : .steht)
        }
    }

    @ViewBuilder private var uhrOderStand: some View {
        if status.recording {
            Zustand(status.interrupted ? .gelb : .signal,
                    status.interrupted ? String(localized: "interrupted") : String(localized: "recording now"),
                    tinte: true)
            if let since = clockStart, !status.interrupted {
                Text(timerInterval: since...Date.distantFuture, countsDown: false)
                    .font(Stil.anzeige(.m).font)
                    .monospacedDigit()
                    .foregroundStyle(T.ink)
                    .lineLimit(1)
                    .minimumScaleFactor(0.6)
            }
        } else {
            Anzeige(status.openItems == 0 ? "0" : "\(status.openItems)", .m)
            Beschriftung(status.openItems == 0 ? String(localized: "all set") : String(localized: "on the way"), farbe: T.ink)
            Text(pcZeile).font(Stil.fein.font).foregroundStyle(T.faint).lineLimit(1)
        }
    }
}
