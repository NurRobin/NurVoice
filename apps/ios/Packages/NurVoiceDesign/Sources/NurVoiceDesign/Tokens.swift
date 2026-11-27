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
    /// The one important thing: record/stop key, selection, switch on, errors.
    public static let signal = Color(uiColor: UIT.signal)
    /// Waiting, working.
    public static let gelb = Color(uiColor: UIT.gelb)
    /// Ready, saved, paired.
    public static let gruen = Color(uiColor: UIT.gruen)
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
    public static let signal = UIColor(rgb: 0xFF5500)
    public static let gelb = UIColor(rgb: 0xFFC300)
    public static let gruen = UIColor(rgb: 0x00A35C)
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
    /// An animation on the one curve, or none with Reduce Motion.
    func nvAnimation<V: Equatable>(_ dauer: Double, value: V) -> some View {
        modifier(NVAnimation(dauer: dauer, value: value))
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
