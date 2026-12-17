import NurVoiceDesign
import NurVoiceKit
import SwiftUI

/// The question "whose machine?" as two large keys, one under the other: the
/// chosen one stays pressed in the signal colour. Used by the pairing step and
/// by the start sheet, so both look alike.
struct ZuordnungsWahl: View {
    let titel: String
    var geraet: String? = nil
    @Binding var auswahl: Ownership

    var body: some View {
        VStack(spacing: 10) {
            wahl(.mine, String(localized: "my pc"))
            wahl(.foreign, String(localized: "someone else’s machine"))
        }
        .accessibilityElement(children: .contain)
        .accessibilityLabel(geraet.map { "\($0), \(titel)" } ?? titel)
    }

    private func wahl(_ wert: Ownership, _ text: String) -> some View {
        let gewaehlt = auswahl == wert
        return Button { auswahl = wert } label: {
            TastenInhalt(text, symbol: gewaehlt ? "checkmark" : nil, breit: true, hoehe: 52)
        }
        .buttonStyle(TasteStyle(gewaehlt ? .primary : .normal, festUnten: gewaehlt))
        .accessibilityAddTraits(gewaehlt ? .isSelected : [])
    }
}
