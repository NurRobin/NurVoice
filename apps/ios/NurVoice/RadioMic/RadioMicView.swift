import NurVoiceDesign
import NurVoiceKit
import SwiftUI

/// Tap, speak, tap: the text lands on the PC's clipboard.
struct RadioMicView: View {
    @Environment(RadioMicController.self) private var mic
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        @Bindable var mic = mic
        NavigationStack {
            VStack(spacing: 28) {
                Spacer()
                status
                Button(action: toggle) {
                    Image(systemName: mic.isStreaming ? "paperplane.circle.fill" : "mic.circle.fill")
                        .resizable()
                        .frame(width: 120, height: 120)
                        .foregroundStyle(mic.isStreaming ? T.signal : T.ink)
                }
                .disabled(mic.phase == .sending || mic.phase == .connecting)
                .accessibilityLabel(mic.isStreaming ? Text("Send") : Text("Speak"))
                Toggle("To the PC's clipboard", isOn: $mic.toClipboard)
                    .toggleStyle(.schalter)
                    .nvStil(.textName)
                    .foregroundStyle(T.ink)
                    .disabled(mic.isStreaming)
                    .padding(.horizontal, 32)
                Spacer()
            }
            .frame(maxWidth: .infinity)
            .background(T.paper)
            .navigationTitle("radio mic.")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Close") {
                        mic.cancel()
                        dismiss()
                    }
                    .disabled(mic.isStreaming)
                }
            }
        }
    }

    @ViewBuilder private var status: some View {
        switch mic.phase {
        case .idle:
            Zustand(.aus, String(localized: "ready"))
        case .connecting:
            ProgressView("Connecting to the PC …")
        case .streaming(let since):
            VStack {
                Text(timerInterval: since...Date.distantFuture, countsDown: false)
                    .font(Stil.anzeige(.l).font)
                    .foregroundStyle(T.ink)
                Zustand(.signal, String(localized: "live at the pc"), verhalten: .atmet, tinte: true)
            }
        case .sending:
            ProgressView("The PC is writing …")
        case .done(let text):
            VStack(spacing: 12) {
                Text(text.isEmpty ? String(localized: "Nothing understood.") : text)
                    .font(.body)
                    .multilineTextAlignment(.leading)
                    .padding()
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .nvStil(.gross)
                    .foregroundStyle(T.ink)
                    .background(T.sunken, in: RoundedRectangle(cornerRadius: T.Radius.karte))
                if mic.toClipboard, !text.isEmpty {
                    Label("Sent to the PC's clipboard", systemImage: "checkmark.circle")
                        .font(.footnote)
                        .foregroundStyle(.secondary)
                }
                Button("Copy here too", systemImage: "doc.on.doc") { mic.copyHere() }
                    .disabled(text.isEmpty)
            }
            .padding(.horizontal)
        case .failed(let message):
            Text(message).nvStil(.klein).foregroundStyle(T.signal).multilineTextAlignment(.center).padding(.horizontal)
        }
    }

    private func toggle() {
        Task {
            if mic.isStreaming {
                await mic.stop()
            } else {
                try? await mic.start()
            }
        }
    }
}
