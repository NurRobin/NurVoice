import NurVoiceDesign
import NurVoiceKit
import SwiftUI

/// "mit dem pc": the phone as the PC's radio microphone, and as the second
/// microphone of a conversation the PC records. Shown on "stand." and in
/// Einstellungen › 01 geräte, not on the record screen.
struct MitDemPC: View {
    @Environment(AppModel.self) private var model
    @Environment(RecordingController.self) private var recorder
    @State private var error: String?

    var body: some View {
        let ohnePC = model.nodes.isEmpty
        VStack(alignment: .leading, spacing: 0) {
            EZeile("funkmikrofon", hinweis: ohnePC ? "erst einen pc koppeln." : nil, info: Erklaerung.funkmikrofon) {
                Button("verbinden") { model.showRadioMic = true }
                    .buttonStyle(.textknopf)
                    .disabled(ohnePC)
            }
            EZeile("zweites mikrofon", hinweis: ohnePC ? "erst einen pc koppeln." : nil,
                   info: Erklaerung.zweitesMikrofon) {
                Button("starten") { starten() }
                    .buttonStyle(.textknopf)
                    .disabled(ohnePC || recorder.isRecording)
            }
            if let error {
                Text(error)
                    .nvStil(.fein)
                    .foregroundStyle(T.signal)
                    .padding(.vertical, 8)
            }
        }
    }

    private func starten() {
        error = nil
        Task {
            do {
                if let pc = model.nodes.first(where: \.active) {
                    UserDefaults.standard.set(pc.device, forKey: Spuren.pcSchluessel)
                }
                UserDefaults.standard.set(RekorderModus.gespraech.rawValue, forKey: "rekorderModus")
                try await recorder.start(kind: .meeting, origin: SecondMic.origin)
                model.tab = .record
            } catch {
                self.error = userMessage(error)
            }
        }
    }
}
