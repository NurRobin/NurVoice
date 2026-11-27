import SwiftUI

/// The small (i) next to a setting or a term that needs explaining: the
/// explanation is never on the page, it opens on demand in a popover
/// (a small sheet on narrow screens is avoided: it stays a popover).
public struct InfoKnopf: View {
    let titel: String
    let text: String
    @State private var offen: Bool

    /// `offen`: open from the start (screenshot scenes).
    public init(_ titel: String, _ text: String, offen: Bool = false) {
        self.titel = titel
        self.text = text
        _offen = State(initialValue: offen)
    }

    public var body: some View {
        Button {
            offen = true
        } label: {
            Image(systemName: "info.circle")
                .font(.system(size: 15, weight: .regular))
                .foregroundStyle(T.muted)
                // 44 pt to hit, without widening the row
                .frame(width: T.treffer, height: T.treffer)
                .contentShape(Rectangle())
                .padding(.horizontal, -12)
                .padding(.vertical, -12)
        }
        .buttonStyle(.plain)
        .accessibilityLabel("Erklärung: \(titel)")
        .popover(isPresented: $offen, arrowEdge: .top) {
            VStack(alignment: .leading, spacing: 8) {
                Beschriftung(titel, farbe: T.ink)
                Text(text)
                    .nvStil(.text)
                    .foregroundStyle(T.ink)
                    .fixedSize(horizontal: false, vertical: true)
            }
            .padding(16)
            .frame(idealWidth: 300, maxWidth: 320, alignment: .leading)
            .background(T.paper)
            .presentationCompactAdaptation(.popover)
            .presentationBackground(T.paper)
        }
    }
}

#Preview("Info") {
    VStack(alignment: .leading) {
        EZeile("verschlüsselte brücke", info: "Wenn kein direkter Weg zum PC geht, lädt das iPhone verschlüsselt über Connect hoch. Connect sieht nur verschlüsselte Daten.") {
            Toggle("", isOn: .constant(true)).labelsHidden().toggleStyle(.schalter)
        }
    }
    .padding()
    .background(T.paper)
}
