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
            .accessibilityLabel("NurVoice aufnehmen")
        case .accessoryRectangular:
            VStack(alignment: .leading, spacing: 2) {
                HStack(spacing: 6) {
                    Circle().frame(width: 8, height: 8)
                    Text("aufnehmen").font(Stil.label.font).tracking(Stil.label.tracking).textCase(.uppercase)
                }
                Text("lange notiz").font(Stil.klein.font)
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .widgetURL(AppGroup.recordURL(kind: "note"))
            .accessibilityElement(children: .combine)
        default:
            // systemSmall has a single tap target: `Link` does nothing there,
            // only `widgetURL` does. Other kinds are in the kind control.
            VStack(alignment: .leading, spacing: 0) {
                HStack {
                    Text("nurvoice.")
                        .font(.custom(Schrift.archivo200, size: 20, relativeTo: .title3))
                        .foregroundStyle(T.ink)
                    Spacer()
                    Led(.aus)
                }
                Spacer(minLength: 8)
                TastenInhalt("aufnehmen", unter: "lange notiz", led: Led(.aus), breit: true)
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
            .accessibilityLabel("NurVoice lange Notiz aufnehmen")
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
        status.openItems == 0 ? "alles da" : "\(status.openItems) unterwegs"
    }

    private var pcZeile: String {
        guard status.pcName != nil else { return "kein pc gekoppelt" }
        return status.pcReachable == true ? "pc erreichbar" : "pc nicht erreichbar"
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
                    Text(status.recording ? (status.interrupted ? "unterbrochen" : "nimmt auf") : unterwegs)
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
            Text("nurvoice.")
                .font(.custom(Schrift.archivo200, size: 20, relativeTo: .title3))
                .foregroundStyle(T.ink)
            Spacer(minLength: 4)
            Led(led, status.recording && !status.interrupted ? .atmet : .steht)
        }
    }

    @ViewBuilder private var uhrOderStand: some View {
        if status.recording {
            Zustand(status.interrupted ? .gelb : .signal, status.interrupted ? "unterbrochen" : "nimmt auf",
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
            Beschriftung(status.openItems == 0 ? "alles da" : "unterwegs", farbe: T.ink)
            Text(pcZeile).font(Stil.fein.font).foregroundStyle(T.faint).lineLimit(1)
        }
    }
}
