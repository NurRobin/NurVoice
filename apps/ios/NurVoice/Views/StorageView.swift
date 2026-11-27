import NurVoiceDesign
import NurVoiceKit
import SwiftUI

/// "05 speicher": what the archive takes on the phone, and "platz
/// freigeben": audio that is safe on a PC and transcribed goes, the
/// recordings stay. How long audio stays is set in 03 übertragung.
struct SpeicherSeite: View {
    @Environment(AppModel.self) private var model
    @State private var overview: StorageOverview?
    @State private var freigegeben = false

    var body: some View {
        EinstellungsSeite(.speicher) {
            if let o = overview {
                SeitenAbschnitt("belegt")
                zeile("audio", "\(Format.bytes(o.audioBytes)) · \(o.audioFiles) dateien")
                zeile("datenbank", Format.bytes(o.databaseBytes))
                zeile("wartende uploads", Format.bytes(o.stagingBytes), info: Erklaerung.wartendeUploads)
                zeile("aufnahmen", "\(o.recordings)")
                zeile("im papierkorb", "\(o.recordingsInTrash)")
                zeile("nur auf diesem iphone", Format.bytes(o.onlyHereBytes), info: Erklaerung.nurHier)

                SeitenAbschnitt("platz")
                EZeile("freigebbar", info: Erklaerung.freigebbar) {
                    Anzeige(Format.bytes(o.freeableBytes), .s)
                }
                Taste(freigegeben ? "freigegeben" : "platz freigeben", led: freigegeben ? Led(.gruen) : nil,
                      breit: true, quittiert: freigegeben) { free() }
                    .disabled(o.freeableFiles == 0)
                    .padding(.top, 18)
            } else {
                Lauflicht().padding(.top, 24)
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
            model.toast = "\(Format.bytes(f.bytes)) freigegeben (\(f.files) Dateien)."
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
        EinstellungsSeite(kopf: "konflikte", titel: "konflikte") {
            if model.conflicts.isEmpty {
                EZeile("keine konflikte.") { EmptyView() }
                    .padding(.top, 18)
            }
            ForEach(model.conflicts, id: \.recording) { c in
                SeitenAbschnitt(c.title ?? "aufnahme")
                fassung("angezeigt", c.shown ?? "(leer)") {
                    model.perform { try $0.resolveNotes(recording: c.recording, notes: c.shown) }
                }
                ForEach(c.versions, id: \.stamp) { v in
                    fassung("andere fassung · \(Date(timeIntervalSince1970: Double(v.atMs) / 1000).formatted(.dateTime.day().month().hour().minute()))",
                            v.text) {
                        model.perform { try $0.resolveNotes(recording: c.recording, notes: v.text) }
                    }
                }
                Button("aufnahme öffnen") { model.showRecording(c.recording) }
                    .buttonStyle(.textknopf)
                    .padding(.top, 6)
            }
        }
    }

    private func fassung(_ label: String, _ text: String, behalten: @escaping () -> Void) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            Beschriftung(label)
            Text(text).nvStil(.text).foregroundStyle(T.ink).textSelection(.enabled)
            Button("diese behalten", action: behalten).buttonStyle(.textknopf)
        }
        .padding(.vertical, 12)
        .frame(maxWidth: .infinity, alignment: .leading)
        .overlay(alignment: .bottom) { Linie() }
    }
}
