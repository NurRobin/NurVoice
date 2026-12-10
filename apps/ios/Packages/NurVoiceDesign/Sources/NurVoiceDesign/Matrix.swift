import SwiftUI

/// A Doto readout. Inside a `Display` it behaves like a real matrix
/// readout: with `geist` the unlit dots of every digit show faintly behind
/// the lit ones (every digit drawn as an 8, in the same place), and the lit
/// dots have a little phosphor (`geistStaerke` below 1 dims the unlit dots,
/// for a readout that is itself grey). Elsewhere it is plain text. Reduce
/// Transparency takes the glow and the unlit dots away, Increase Contrast the glow.
public struct DotoText: View {
    let text: String
    let font: Font
    let farbe: Color
    let schein: CGFloat
    let geist: Bool
    let geistStaerke: Double
    @Environment(\.imDisplay) private var imDisplay
    @Environment(\.accessibilityReduceTransparency) private var ohneTransparenz
    @Environment(\.colorSchemeContrast) private var kontrast

    /// `schein`: radius of the glow in points; `geist`: show the unlit dots.
    public init(_ text: String, font: Font, farbe: Color, schein: CGFloat = 4, geist: Bool = true,
                geistStaerke: Double = 1) {
        self.text = text
        self.font = font
        self.farbe = farbe
        self.schein = schein
        self.geist = geist
        self.geistStaerke = geistStaerke
    }

    public var body: some View {
        if imDisplay {
            Text(text)
                .font(font)
                .monospacedDigit()
                .foregroundStyle(farbe)
                .shadow(color: ohneTransparenz || kontrast == .increased ? .clear : farbe.opacity(0.32),
                        radius: max(1.5, schein))
                .background(alignment: .leading) {
                    if geist && !ohneTransparenz {
                        Text(String(text.map { $0.isNumber ? "8" : $0 }))
                            .font(font)
                            .monospacedDigit()
                            .foregroundStyle(T.geisterziffer.opacity(geistStaerke))
                            .accessibilityHidden(true)
                    }
                }
        } else {
            Text(text).font(font).monospacedDigit().foregroundStyle(farbe)
        }
    }
}
