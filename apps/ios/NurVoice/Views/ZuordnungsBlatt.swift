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
    /// The rows as the sheet opened: saving an answer takes the node out of
    /// `model.unaskedNodes`, and the rows must not vanish under the user.
    @State private var geraete: [DeviceInfo] = []
    @State private var antworten = OwnershipAnswers([])
    @State private var busy = false

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 22) {
                ForEach(geraete, id: \.id) { device in
                    VStack(alignment: .leading, spacing: 10) {
                        Text(verbatim: device.name)
                            .nvStil(.textTitel)
                            .foregroundStyle(T.ink)
                            .lineLimit(2)
                        ZuordnungsWahl(titel: String(localized: "whose machine?"), auswahl: Binding(
                            get: { antworten[device.id] },
                            set: { antworten[device.id] = $0 }
                        ))
                    }
                }
                Taste(String(localized: "continue"), art: .primary, breit: true, hoehe: 47) { speichern() }
                    .disabled(!antworten.complete || busy)
            }
            .padding(.horizontal, T.Raum.rand)
            .padding(.top, 24)
            .padding(.bottom, 16)
        }
        .background(T.paper)
        .presentationBackground(T.paper)
        .onAppear {
            guard geraete.isEmpty else { return }
            geraete = model.unaskedNodes
            antworten = OwnershipAnswers(geraete.map { ($0.id, $0.claimsOwn) })
            // nothing left to ask: never show an empty sheet
            if geraete.isEmpty { schliessen() }
        }
    }

    /// `model.showOwnership` is what presents the sheet; `dismiss` alone did
    /// not reliably reset it, so the flag is cleared first-hand.
    private func schliessen() {
        model.showOwnership = false
        dismiss()
    }

    private func speichern() {
        busy = true
        let fragen = geraete.filter { antworten[$0.id] != .unasked }.map { ($0.id, antworten[$0.id]) }
        // close at once: connecting and syncing to the answered nodes goes on
        // in the model, the sheet has nothing more to show
        schliessen()
        Task {
            for (id, antwort) in fragen { await model.setOwnership(id, antwort) }
        }
    }
}

/// Shows the sheet once at the start, not over the pairing sheet or the lock.
struct ZuordnungsFrage: ViewModifier {
    @Environment(AppModel.self) private var model

    private var offen: Bool {
        model.showOwnership && !model.unaskedNodes.isEmpty && !model.showPairing && model.pendingPairingCode == nil && !model.lock.isLocked
    }

    func body(content: Content) -> some View {
        content.sheet(isPresented: Binding(get: { offen }, set: { model.showOwnership = $0 })) {
            ZuordnungsBlatt()
                .presentationDetents([.medium, .large])
        }
    }
}
