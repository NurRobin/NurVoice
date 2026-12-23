import NurVoiceDesign
import NurVoiceKit
import SwiftUI

/// "cloud": the monthly subscription, opened from the cloud row on the
/// devices page and from a job that waits for it. Price and free
/// introduction come from the store; the text names who computes, because
/// the purchase is the consent.
struct KaufBlatt: View {
    @Environment(AppModel.self) private var model
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        NavigationStack {
            ScrollView {
                VStack(alignment: .leading, spacing: 0) {
                    Abschnitt("cloud")
                    if let t = model.abonnementZeile {
                        EZeile(String(localized: "subscription"), hinweis: t.introText) {
                            Text(t.priceText)
                                .nvStil(.klein)
                                .foregroundStyle(T.ink)
                                .multilineTextAlignment(.trailing)
                        }
                        if let processor = model.cloud.processor {
                            Text(Erklaerung.kauf(processor: processor))
                                .nvStil(.fein)
                                .foregroundStyle(T.muted)
                                .fixedSize(horizontal: false, vertical: true)
                                .padding(.top, 14)
                        }
                        Taste(String(localized: "subscribe"), art: .primary, breit: true) {
                            Task { await model.kaufen() }
                        }
                        .disabled(!model.kaufMoeglich || model.store.buying)
                        .padding(.top, 18)
                    }
                }
                .padding(.horizontal, T.Raum.rand)
                .padding(.top, 8)
                .padding(.bottom, 24)
            }
            .scrollBounceBehavior(.basedOnSize)
            .background(T.paper)
            .navigationTitle("cloud")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button(role: .close) { dismiss() }
                }
            }
        }
        .presentationDetents([.medium])
    }
}
