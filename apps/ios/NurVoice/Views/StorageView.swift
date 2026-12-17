import NurVoiceDesign
import NurVoiceKit
import SwiftUI

/// "05 storage": what the archive takes on the phone, and "free up
/// space": audio that is safe on a PC and transcribed goes, the
/// recordings stay. How long audio stays is set in 03 transfer.
struct SpeicherSeite: View {
    @Environment(AppModel.self) private var model
    @State private var overview: StorageOverview?
    @State private var freigegeben = false
    @State private var g = Gesichert()
    @AppStorage(DeviceRestore.switchKey) private var backup = false

    var body: some View {
        EinstellungsSeite(.speicher) {
            if let o = overview {
                SeitenAbschnitt(String(localized: "used"))
                zeile("audio", String(localized: "\(Format.bytes(o.audioBytes)) · \(o.audioFiles) files"))
                zeile(String(localized: "database"), Format.bytes(o.databaseBytes))
                zeile(String(localized: "pending uploads"), Format.bytes(o.stagingBytes), info: Erklaerung.wartendeUploads)
                zeile(String(localized: "recordings"), "\(o.recordings)")
                zeile(String(localized: "in the trash"), "\(o.recordingsInTrash)")
                zeile(String(localized: "only on this iphone"), Format.bytes(o.onlyHereBytes), info: Erklaerung.nurHier)

                SeitenAbschnitt(String(localized: "space"))
                EZeile(String(localized: "can be freed"), info: Erklaerung.freigebbar) {
                    Anzeige(Format.bytes(o.freeableBytes), .s)
                }
                Taste(freigegeben ? String(localized: "freed") : String(localized: "free up space"),
                      led: freigegeben ? Led(.gruen) : nil,
                      breit: true, quittiert: freigegeben) { free() }
                    .disabled(o.freeableFiles == 0)
                    .padding(.top, 18)
            } else {
                Lauflicht().padding(.top, 24)
            }

            SeitenAbschnitt(String(localized: "backup"))
            EZeile(String(localized: "texts in the iphone backup"), info: Erklaerung.backup, gesichert: g.ist("backup")) {
                Schalter(String(localized: "Texts in the iPhone backup"), an: Binding(get: { backup }, set: { on in
                    backup = on
                    model.applyBackupPolicy()
                    g.melden("backup")
                }))
            }
        }
        .onAppear(perform: reload)
    }

    private func zeile(_ name: String, _ wert: String, info: String? = nil) -> some View {
        EZeile(name, info: info) {
            Text(wert).nvStil(.klein).foregroundStyle(T.muted)
        }
    }

    private func reload() {
        overview = try? model.core?.storageOverview()
    }

    private func free() {
        guard let core = model.core else { return }
        do {
            let f = try core.freeSpace(policy: RetentionPolicy(keepDays: model.settings.keepAudioDays, targetBytes: 0))
            model.toast = String(localized: "\(Format.bytes(f.bytes)) freed (\(f.files) files).")
            freigegeben = true
        } catch {
            model.toast = userMessage(error)
        }
        reload()
        model.reloadAll()
    }
}

/// Notes edited on two devices at once: every version is visible, one is
/// kept. Nothing is lost silently.
struct ConflictsView: View {
    @Environment(AppModel.self) private var model

    var body: some View {
        EinstellungsSeite(kopf: String(localized: "conflicts"), titel: String(localized: "conflicts")) {
            if model.conflicts.isEmpty {
                EZeile(String(localized: "no conflicts.")) { EmptyView() }
                    .padding(.top, 18)
            }
            ForEach(model.conflicts, id: \.recording) { c in
                SeitenAbschnitt(c.title ?? String(localized: "recording"))
                fassung(String(localized: "shown"), c.shown ?? String(localized: "(empty)")) {
                    model.perform { try $0.resolveNotes(recording: c.recording, notes: c.shown) }
                }
                ForEach(c.versions, id: \.stamp) { v in
                    fassung(String(localized: "other version · \(Clock.format(Date(timeIntervalSince1970: Double(v.atMs) / 1000), date: "dMMM"))"),
                            v.text) {
                        model.perform { try $0.resolveNotes(recording: c.recording, notes: v.text) }
                    }
                }
                Button("open recording") { model.showRecording(c.recording) }
                    .buttonStyle(.textknopf)
                    .padding(.top, 6)
            }
        }
    }

    private func fassung(_ label: String, _ text: String, behalten: @escaping () -> Void) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            Beschriftung(label)
            Text(text).nvStil(.text).foregroundStyle(T.ink).textSelection(.enabled)
            Button("keep this one", action: behalten).buttonStyle(.textknopf)
        }
        .padding(.vertical, 12)
        .frame(maxWidth: .infinity, alignment: .leading)
        .overlay(alignment: .bottom) { Linie() }
    }
}
