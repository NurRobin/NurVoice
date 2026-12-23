import SwiftUI
import UIKit

/// The tokens of the NurVoice look, named like the desktop app's `T`
/// (crates/nurvoice-ui/ui/bausteine.slint).
public enum T {
    // MARK: colours (light / dark)

    /// Background of the tab roots.
    public static let canvas = Color(uiColor: UIT.canvas)
    /// Pushed pages, sheets, cards, key caps, the Live Activity.
    public static let paper = Color(uiColor: UIT.paper)
    /// Pressed row, the played sentence, empty band strokes.
    public static let sunken = Color(uiColor: UIT.sunken)
    /// Text, 2 pt section rules, key border and base.
    public static let ink = Color(uiColor: UIT.ink)
    public static let muted = Color(uiColor: UIT.muted)
    /// Labels, hints, times. Becomes `muted` with "Increase Contrast".
    public static let faint = Color(uiColor: UIT.faint)
    /// 1 pt dividers between rows.
    public static let rule = Color(uiColor: UIT.rule)
    /// An LED that is off, the ring of an LED radio.
    public static let led = Color(uiColor: UIT.led)
    /// A cut-out of the display's front plate that is not lit (stage bar):
    /// 2.0:1 against the light mode's plate and 2.2:1 against the dark
    /// mode's, readable but plainly off; 2.8:1 and 3.0:1 with "Increase
    /// Contrast", where the stroke gets heavier too and the grey stays far
    /// enough from the lit green (2.0:1) to tell "done" from "off". Meant for the inside of `Display`, which is dark in both modes.
    public static let aussparung = Color(uiColor: UIT.aussparung)
    /// The red LED of an error behind a cut-out. Orange (`signal`) and yellow
    /// stay "working"; this one only ever means "went wrong".
    public static let fehlerlicht = Color(uiColor: UIT.fehlerlicht)
    /// The one important thing: record/stop key, selection, switch on, errors.
    public static let signal = Color(uiColor: UIT.signal)
    /// Waiting, working.
    public static let gelb = Color(uiColor: UIT.gelb)
    /// Ready, saved, paired.
    public static let gruen = Color(uiColor: UIT.gruen)
    /// The light of a green LED (stage bar, lamps in the display): fuller and
    /// brighter than `gruen`, which stays the text and status colour.
    public static let ledGruen = Color(uiColor: UIT.ledGruen)
    /// The unlit dots of a display's matrix (the "88:88" behind the time):
    /// barely above the glass, decoration only.
    public static let geisterziffer = Color(white: 1, opacity: 0.075)
    /// The turntable's matt surface: centre and rim (light: a pale matt
    /// plate; dark: black vinyl).
    public static let tellerMitte = Color(uiColor: UIT.tellerMitte)
    public static let tellerRand = Color(uiColor: UIT.tellerRand)
    /// The turntable's base in dark mode: dark above, with a lit edge at its lower rim.
    public static let tellerSockel = Color(uiColor: UIT.tellerSockel)
    public static let tellerSockelKante = Color(uiColor: UIT.tellerSockelKante)
    /// Text and glyphs on orange, in both modes.
    public static let onSignal = Color(uiColor: UIT.onSignal)
    /// A swipe action or filled button that is not the signal: ink in light
    /// mode, a raised grey in dark mode, so the system's white glyph keeps
    /// at least 4.5:1 in both (light 18:1, dark 5:1; 3.7:1 against canvas).
    public static let aktion = Color(uiColor: UIT.aktion)
    /// The device's display (recorder, modem): dark in both modes.
    public static let display = Color(uiColor: UIT.display)
    /// The display's frame: ink in light mode, a rule in dark mode.
    public static let displayRand = Color(uiColor: UIT.displayRand)

    /// The device display's height at the default text size: the recorder and
    /// the modem share it, so the display does not jump when one becomes the other.
    public static let displayHoehe: CGFloat = 250

    // MARK: spacing, radii

    /// The spacing steps: 4 · 8 · 12 · 16 · 24 · 32 · 36.
    public enum Raum {
        public static let x1: CGFloat = 4
        public static let x2: CGFloat = 8
        public static let x3: CGFloat = 12
        public static let x4: CGFloat = 16
        public static let x6: CGFloat = 24
        public static let x8: CGFloat = 32
        public static let x9: CGFloat = 36
        /// Side margin of every page.
        public static let rand: CGFloat = 16
        /// Space above a section.
        public static let abschnitt: CGFloat = 30
        /// The widest a page's content gets, without its side margins.
        public static let spalte: CGFloat = 720
    }

    /// Nearly square: no other radii in the content.
    public enum Radius {
        public static let taste: CGFloat = 3
        public static let karte: CGFloat = 3
        public static let schalter: CGFloat = 3
        public static let knauf: CGFloat = 2
        public static let pegel: CGFloat = 1
    }

    /// Minimum hit area of anything tappable.
    public static let treffer: CGFloat = 44

    /// Base sizes of the stage bar in points at the default text size. A view
    /// scales them with `@ScaledMetric(relativeTo: .body)`, so they follow
    /// Dynamic Type like the text beside them.
    public enum Stadien {
        /// The symbol of a stage.
        public static let symbol: CGFloat = 27
        /// The square one stage occupies.
        public static let feld: CGFloat = 36
        /// The pilot lamp of an error beside a symbol.
        public static let lampe: CGFloat = 11
        /// The largest size the bar follows, so four stages stay in one row.
        public static let hoechste: DynamicTypeSize = .accessibility2
        /// Space between the display's text and the row of stages.
        public static let abstand: CGFloat = 8
        /// How far the light of a lit opening reaches onto the plate.
        public static let hof: CGFloat = 8
        /// Depth of an opening's edge: the shadow of its upper wall and the
        /// lit lip below.
        public static let fase: CGFloat = 1.0
    }

    // MARK: motion

    /// Key goes down (3 pt).
    public static let druck: Double = 0.07
    /// Colour changes.
    public static let schnell: Double = 0.12
    /// Band stroke, "gesichert" slides in, a new row slides in.
    public static let dauer: Double = 0.26
    /// The switch knob.
    public static let knauf: Double = 0.14
    /// One step of a moving LED.
    public static let ledSchritt: Double = 0.3

    /// How a lamp behind the front plate lights and goes out, like a
    /// filament: the core warms up slowly (sluggish first, then quickly), the
    /// halo on the plate follows a little later, and a lamp that goes out
    /// glows on for a moment. With Reduce Motion everything switches at once.
    public enum Glueh {
        /// The core warms up.
        public static let kernAn: Double = 0.42
        /// The halo warms up, after `hofVerzug`.
        public static let hofAn: Double = 0.4
        public static let hofVerzug: Double = 0.14
        /// The afterglow of the core and of the halo.
        public static let kernAus: Double = 0.22
        public static let hofAus: Double = 0.3
        /// A running light's lamps: a quick start, the afterglow forms its tail.
        public static let huschAn: Double = 0.07
        public static let huschAus: Double = 0.2
        /// Between two steps of a lamp that breathes in steps.
        public static let glaettung: Double = T.ledSchritt
        /// A breathing opening: one breath, and how dim it gets (of full light).
        public static let atem: Double = T.ledSchritt * 4
        public static let atemTiefe: Double = 0.45
        public static let blinkTiefe: Double = 0.3
        /// A blinking opening changes in this time, not at once.
        public static let blink: Double = 0.12

        /// Warming up: sluggish at first, then quicker, like a filament.
        public static func an(_ dauer: Double) -> Animation {
            .timingCurve(0.55, 0.06, 0.68, 0.19, duration: dauer)
        }

        /// Cooling down: fast at first, then slowly.
        public static func aus(_ dauer: Double) -> Animation {
            .easeOut(duration: dauer)
        }
    }

    /// The one curve of every transition, `cubic-bezier(0.2, 0, 0, 1)`.
    public static func kurve(_ dauer: Double) -> Animation {
        .timingCurve(0.2, 0, 0, 1, duration: dauer)
    }
}

/// The same colours as `UIColor`, for UIKit appearance and Canvas-free code.
public enum UIT {
    public static let canvas = dynamic(0xEEEEEC, 0x111111)
    public static let paper = dynamic(0xFFFFFF, 0x191919)
    public static let sunken = dynamic(0xE2E2DF, 0x222221)
    public static let ink = dynamic(0x121212, 0xEDEDEA)
    public static let muted = dynamic(0x5F5F5C, 0xA3A39F)
    public static let faint = UIColor { tc in
        let dark = tc.userInterfaceStyle == .dark
        if tc.accessibilityContrast == .high {
            return UIColor(rgb: dark ? 0xA3A39F : 0x5F5F5C)
        }
        return UIColor(rgb: dark ? 0x6F6F6B : 0x8C8C88)
    }
    public static let rule = dynamic(0xD4D4D0, 0x2E2E2C)
    public static let led = dynamic(0xB3B3AE, 0x4A4A47)
    public static let aussparung = UIColor { tc in
        UIColor(rgb: tc.accessibilityContrast == .high ? 0x5E5E5A : 0x4A4A47)
    }
    public static let fehlerlicht = UIColor(rgb: 0xFF2D55)
    public static let signal = UIColor(rgb: 0xFF5500)
    public static let gelb = UIColor(rgb: 0xFFC300)
    public static let gruen = UIColor(rgb: 0x00A35C)
    public static let ledGruen = UIColor(rgb: 0x12D65C)
    public static let tellerMitte = dynamic(0xFBFBF9, 0x1D1D1C)
    public static let tellerRand = dynamic(0xE7E7E3, 0x0E0E0E)
    public static let tellerSockel = dynamic(0x121212, 0x121212)
    public static let tellerSockelKante = dynamic(0x6B6B69, 0x6B6B69)
    public static let onSignal = UIColor(rgb: 0x121212)
    public static let aktion = dynamic(0x121212, 0x6F6F6B)
    public static let display = dynamic(0x161615, 0x0A0A0A)
    public static let displayRand = dynamic(0x121212, 0x2E2E2C)

    static func dynamic(_ light: UInt32, _ dark: UInt32) -> UIColor {
        UIColor { $0.userInterfaceStyle == .dark ? UIColor(rgb: dark) : UIColor(rgb: light) }
    }
}

extension UIColor {
    convenience init(rgb: UInt32) {
        self.init(red: CGFloat((rgb >> 16) & 0xFF) / 255,
                  green: CGFloat((rgb >> 8) & 0xFF) / 255,
                  blue: CGFloat(rgb & 0xFF) / 255,
                  alpha: 1)
    }
}

public extension View {
    /// Keeps the content of a list in one centred column on a wide screen.
    func lesespalte() -> some View {
        modifier(Lesespalte())
    }

    /// An animation on the one curve, or none with Reduce Motion.
    func nvAnimation<V: Equatable>(_ dauer: Double, value: V) -> some View {
        modifier(NVAnimation(dauer: dauer, value: value))
    }
}

public extension EnvironmentValues {
    /// How far a `lesespalte` stands in from each side. Pinned section
    /// headers span the whole list and keep it themselves.
    @Entry var spaltenrand: CGFloat = 0
}

/// A tab's title over its column in a wide window, where the navigation
/// bar would put it at the screen's edge.
public struct SpaltenTitel: View {
    let text: String

    public init(_ text: String) { self.text = text }

    public var body: some View {
        Text(text)
            .nvStil(.titel)
            .foregroundStyle(T.ink)
            .padding(.bottom, 8)
            .accessibilityAddTraits(.isHeader)
    }
}

private struct Lesespalte: ViewModifier {
    @State private var rand: CGFloat = 0

    func body(content: Content) -> some View {
        content
            .contentMargins(.horizontal, rand, for: .scrollContent)
            .environment(\.spaltenrand, rand)
            .onGeometryChange(for: CGFloat.self) { $0.size.width } action: { breite in
                rand = max(0, (breite - T.Raum.spalte) / 2 - T.Raum.rand)
            }
    }
}

private struct NVAnimation<V: Equatable>: ViewModifier {
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    let dauer: Double
    let value: V

    func body(content: Content) -> some View {
        content.animation(reduceMotion ? nil : T.kurve(dauer), value: value)
    }
}
