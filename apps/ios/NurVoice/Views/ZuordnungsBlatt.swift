import NurVoiceDesign
import NurVoiceKit
import SwiftUI

/// Asked once at the start for every paired node that has no answer yet (a
/// pairing from before the question): the same question as when pairing,
/// preselected from what the node said of itself. Nothing flows to such a
/// node, and a sync does not call itself done, until this is answered.
struct ZuordnungsBlatt: View {
    @Environment(AppModel.self) private var model
    @Environment(\.dismiss) private var dismiss
    @State private var antworten = OwnershipAnswers([])
    @State private var busy = false

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 18) {
                ForEach(model.unaskedNodes, id: \.id) { device in
                    VStack(alignment: .leading, spacing: 8) {
                        Beschriftung(device.name)
                        Optionen(String(localized: "whose machine?"), auswahl: Binding(
                            get: { antworten[device.id] },
                            set: { antworten[device.id] = $0 }
                        ), optionen: [
                            (Ownership.mine, String(localized: "my pc")),
                            (Ownership.foreign, String(localized: "someone else’s machine")),
                        ])
                    }
                }
                Taste(String(localized: "continue"), art: .primary, breit: true, hoehe: 47) { speichern() }
                    .disabled(!antworten.complete || busy)
            }
            .padding(.horizontal, T.Raum.rand)
            .padding(.top, 24)
        }
        .onAppear { antworten = OwnershipAnswers(model.unaskedNodes.map { ($0.id, $0.claimsOwn) }) }
    }

    private func speichern() {
        busy = true
        Task {
            defer { busy = false }
            for device in model.unaskedNodes where antworten[device.id] != .unasked {
                await model.setOwnership(device.id, antworten[device.id])
            }
            dismiss()
        }
    }
}

/// Shows the sheet once at the start, not over the pairing sheet or the lock.
struct ZuordnungsFrage: ViewModifier {
    @Environment(AppModel.self) private var model

    private var offen: Bool {
        model.showOwnership && !model.showPairing && model.pendingPairingCode == nil && !model.lock.isLocked
    }

    func body(content: Content) -> some View {
        content.sheet(isPresented: Binding(get: { offen }, set: { model.showOwnership = $0 })) {
            ZuordnungsBlatt()
                .presentationDetents([.medium, .large])
        }
    }
}
