import SwiftUI

/// The square switch (desktop `Schalter`), 50 × 28 with a 20 pt knob; on
/// is orange. A `ToggleStyle`, so it stays a real `Toggle` for VoiceOver.
public struct SchalterStyle: ToggleStyle {
    @Environment(\.isEnabled) private var isEnabled

    public init() {}

    public func makeBody(configuration: Configuration) -> some View {
        HStack(spacing: T.Raum.x4) {
            configuration.label
            Spacer(minLength: 0)
            Schalterkoerper(an: configuration.isOn)
                .opacity(isEnabled ? 1 : 0.4)
        }
        .contentShape(Rectangle())
        .onTapGesture {
            if isEnabled { configuration.isOn.toggle() }
        }
        .frame(minHeight: T.treffer)
        .haptik(trigger: configuration.isOn) { _, an in an ? .schalterAn : .schalterAus }
        .accessibilityRepresentation {
            Toggle(isOn: configuration.$isOn) { configuration.label }
                .toggleStyle(.switch)
        }
    }
}

private struct Schalterkoerper: View {
    let an: Bool

    var body: some View {
        let shape = RoundedRectangle(cornerRadius: T.Radius.schalter)
        ZStack(alignment: an ? .trailing : .leading) {
            shape.fill(an ? T.signal : T.paper)
            RoundedRectangle(cornerRadius: T.Radius.knauf)
                .fill(an ? T.onSignal : T.ink)
                .frame(width: 20, height: 20)
                .padding(3)
        }
        .overlay(shape.strokeBorder(T.ink, lineWidth: 1))
        .frame(width: 50, height: 28)
        .nvAnimation(T.knauf, value: an)
    }
}

public extension ToggleStyle where Self == SchalterStyle {
    static var schalter: SchalterStyle { SchalterStyle() }
}

/// LED radios in a row (desktop `Optionen`), replacing the segmented
/// picker: the chosen one has an orange LED and an ink word, the others a
/// grey ring and a faint word. Stacks vertically when the row does not fit.
public struct Optionen<Wert: Hashable>: View {
    let titel: String
    @Binding var auswahl: Wert
    let optionen: [(wert: Wert, text: String)]

    /// `titel` names the choice for VoiceOver, which sees a picker.
    public init(_ titel: String, auswahl: Binding<Wert>, optionen: [(wert: Wert, text: String)]) {
        self.titel = titel
        self._auswahl = auswahl
        self.optionen = optionen
    }

    public var body: some View {
        ViewThatFits(in: .horizontal) {
            HStack(spacing: 18) { knoepfe }
            VStack(alignment: .leading, spacing: 0) { knoepfe }
        }
        .haptik(.auswahl, trigger: auswahl)
        .accessibilityRepresentation {
            Picker(titel, selection: $auswahl) {
                ForEach(optionen.indices, id: \.self) { i in
                    Text(optionen[i].text).tag(optionen[i].wert)
                }
            }
            .pickerStyle(.segmented)
        }
    }

    private var knoepfe: some View {
        ForEach(optionen.indices, id: \.self) { i in
            let o = optionen[i]
            let gewaehlt = o.wert == auswahl
            Button {
                auswahl = o.wert
            } label: {
                HStack(spacing: 7) {
                    Led(gewaehlt ? .signal : .ring)
                    Beschriftung(o.text, farbe: gewaehlt ? T.ink : T.faint)
                        .fixedSize()
                }
                .frame(minHeight: T.treffer)
                .contentShape(Rectangle())
            }
            .buttonStyle(WahlStyle())
        }
    }
}

/// An option as it is, also while the choice is disabled: what is chosen
/// stays readable, only the tap does nothing.
private struct WahlStyle: ButtonStyle {
    func makeBody(configuration: Configuration) -> some View {
        configuration.label.opacity(configuration.isPressed ? 0.6 : 1)
    }
}

#Preview("Schalter hell") {
    SchalterVorschau()
}

#Preview("Schalter dunkel") {
    SchalterVorschau().preferredColorScheme(.dark)
}

private struct SchalterVorschau: View {
    @State private var an = true
    @State private var aus = false
    @State private var filter = 0

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            Toggle(isOn: $an) { Text("only on wi-fi").nvStil(.textName) }
            Toggle(isOn: $aus) { Text("pause in low power mode").nvStil(.textName) }
            Optionen("List", auswahl: $filter, optionen: [(0, "inbox"), (1, "all"), (2, "trash")])
        }
        .toggleStyle(.schalter)
        .foregroundStyle(T.ink)
        .padding(T.Raum.rand)
        .frame(maxHeight: .infinity, alignment: .top)
        .background(T.canvas)
    }
}
