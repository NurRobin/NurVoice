#if DEBUG
import NurVoiceDesign
import NurVoiceKit
import SwiftUI
import WidgetKit

/// Debug builds only: the Live Activity, Dynamic Island and widget faces
/// side by side for screenshots (`-nvSample aktivitaet` / `widgets`); the
/// simulator cannot be put on the lock screen from a script.
struct AktivitaetVorschau: View {
    let scene: SampleData

    private var seit: Date { .now.addingTimeInterval(-271) }

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 14) {
                if scene == .aktivitaet { aktivitaet } else { widgets }
            }
            .padding(.horizontal, T.Raum.rand)
            .padding(.top, 8)
            .padding(.bottom, 40)
        }
        .background(T.canvas)
    }

    @ViewBuilder private var aktivitaet: some View {
        let laeuft = Aktivitaet(kind: "note", state: .recording(since: seit, markers: 2), veraltet: false)
        Abschnitt(String(localized: "lock screen"))
        AktivitaetSperre(a: laeuft)
            .background(T.paper, in: RoundedRectangle(cornerRadius: 24))
        AktivitaetSperre(a: Aktivitaet(kind: "note", state: .init(state: "queued", recordedMs: 271_000), veraltet: false))
            .background(T.paper, in: RoundedRectangle(cornerRadius: 24))
        Abschnitt(String(localized: "compact"))
        HStack {
            AktivitaetKompaktLinks(a: laeuft)
            Spacer()
            AktivitaetKompaktRechts(a: laeuft)
        }
        .padding(.horizontal, 18)
        .frame(width: 250, height: 37)
        .background(.black, in: Capsule())
        .frame(maxWidth: .infinity)
        Abschnitt(String(localized: "minimal"))
        HStack(spacing: 10) {
            Capsule().fill(.black).frame(width: 125, height: 37)
            ScheibenRing(farbe: T.signal, groesse: 14).frame(width: 37, height: 37).background(.black, in: Circle())
        }
        .frame(maxWidth: .infinity)
        Abschnitt(String(localized: "expanded"))
        AktivitaetInsel(a: laeuft)
            .padding(22)
            .background(.black, in: RoundedRectangle(cornerRadius: 44))
    }

    @ViewBuilder private var widgets: some View {
        let status = RecorderStatus(openItems: 2, pcName: "werkstatt-pc", pcReachable: true)
        Abschnitt(String(localized: "lock screen"))
        StatusWidgetView(status: status, familie: .accessoryRectangular)
            .foregroundStyle(.white)
            .padding(12)
            .frame(width: 170, height: 76, alignment: .leading)
            .background(.gray.opacity(0.6), in: RoundedRectangle(cornerRadius: 16))
        Abschnitt(String(localized: "home"))
        HStack(spacing: 14) {
            RecordWidgetView(familie: .systemSmall)
                .padding(16)
                .frame(width: 170, height: 170)
                .background(T.paper, in: RoundedRectangle(cornerRadius: 22))
            StatusWidgetView(status: status, familie: .systemSmall)
                .padding(16)
                .frame(width: 170, height: 170)
                .background(T.paper, in: RoundedRectangle(cornerRadius: 22))
        }
        StatusWidgetView(status: status, familie: .systemMedium)
            .padding(16)
            .frame(width: 354, height: 170)
            .background(T.paper, in: RoundedRectangle(cornerRadius: 22))
    }
}
#endif
