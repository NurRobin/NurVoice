import SwiftUI
import UIKit

/// The PostScript names of the bundled fonts (crates/nurvoice-ui/fonts,
/// OFL). The app and the widget extension list them under `UIAppFonts`.
public enum Schrift {
    public static let archivo200 = "Archivo-W200"
    public static let archivo250 = "Archivo-W250"
    public static let archivo300 = "Archivo-W300"
    public static let archivo350 = "Archivo-W350"
    public static let archivo450 = "Archivo-W450"
    public static let archivoWide = "ArchivoWide-W560"
    public static let doto = "Doto-Bold"

    /// The font files, as bundled (for the licence page and checks).
    public static let dateien = [
        "Archivo-200.ttf", "Archivo-250.ttf", "Archivo-300.ttf", "Archivo-350.ttf",
        "Archivo-450.ttf", "ArchivoWide-560.ttf", "Doto-700.ttf",
    ]
}

/// A size of the Doto readout.
public enum AnzeigeGroesse: Sendable {
    /// 92 pt, the recording clock.
    case xl
    /// 44 pt, the Live Activity clock.
    case l
    /// 28 pt, codes and big figures.
    case m
    /// 16 pt, player time, marks, percent.
    case s
}

/// The type scale. Every style scales with Dynamic Type (`relativeTo:`).
public enum Stil: Sendable {
    /// Large title, lowercase with a period: Archivo 200 · 34.
    case titel
    /// Title of a recording (the user's spelling): Archivo 200 · 30.
    case titelBlatt
    /// Transcript: Archivo 300 · 20.
    case gross
    /// Row text: Archivo 300 · 17.
    case text
    /// The title part of a row: Archivo 450 · 17.
    case textTitel
    /// A setting's name: Archivo 350 · 17.
    case textName
    /// Compact rows: Archivo 300 · 15.
    case klein
    /// Hints, meta line: Archivo 300 · 13.
    case fein
    /// Time column: Archivo 350 · 13.
    case feinZeit
    /// Section title: Archivo Wide 560 · 12, capitals.
    case gruppe
    /// Keys, options, states, days: Archivo Wide 560 · 11, capitals.
    case label
    /// Doto readout.
    case anzeige(AnzeigeGroesse)

    public var font: Font {
        switch self {
        case .titel: .custom(Schrift.archivo200, size: 34, relativeTo: .largeTitle)
        case .titelBlatt: .custom(Schrift.archivo200, size: 30, relativeTo: .title)
        case .gross: .custom(Schrift.archivo300, size: 20, relativeTo: .title3)
        case .text: .custom(Schrift.archivo300, size: 17, relativeTo: .body)
        case .textTitel: .custom(Schrift.archivo450, size: 17, relativeTo: .body)
        case .textName: .custom(Schrift.archivo350, size: 17, relativeTo: .body)
        case .klein: .custom(Schrift.archivo300, size: 15, relativeTo: .subheadline)
        case .fein: .custom(Schrift.archivo300, size: 13, relativeTo: .footnote)
        case .feinZeit: .custom(Schrift.archivo350, size: 13, relativeTo: .footnote)
        case .gruppe: .custom(Schrift.archivoWide, size: 12, relativeTo: .caption)
        case .label: .custom(Schrift.archivoWide, size: 11, relativeTo: .caption2)
        case .anzeige(.xl): .custom(Schrift.doto, size: 92, relativeTo: .largeTitle)
        case .anzeige(.l): .custom(Schrift.doto, size: 44, relativeTo: .title)
        case .anzeige(.m): .custom(Schrift.doto, size: 28, relativeTo: .title2)
        case .anzeige(.s): .custom(Schrift.doto, size: 16, relativeTo: .callout)
        }
    }

    /// Letter spacing in points.
    public var tracking: CGFloat {
        switch self {
        case .titel: -0.6
        case .titelBlatt: -0.5
        case .gruppe: 1.1
        case .label: 0.66
        default: 0
        }
    }

    /// Extra space between lines (line height 1.3 for the transcript).
    public var zeilenabstand: CGFloat {
        switch self {
        case .gross: 6
        case .text, .textTitel, .textName: 3
        default: 0
        }
    }

    public var versalien: Bool {
        switch self {
        case .gruppe, .label: true
        default: false
        }
    }
}

public extension View {
    /// Font, tracking, line spacing and case of a style.
    func nvStil(_ stil: Stil) -> some View {
        font(stil.font)
            .tracking(stil.tracking)
            .lineSpacing(stil.zeilenabstand)
            .textCase(stil.versalien ? .uppercase : nil)
    }
}

public extension T {
    static let titel = Stil.titel.font
    static let titelBlatt = Stil.titelBlatt.font
    static let gross = Stil.gross.font
    static let text = Stil.text.font
    static let klein = Stil.klein.font
    static let fein = Stil.fein.font
    static let gruppe = Stil.gruppe.font
    static let label = Stil.label.font
    static func anzeige(_ g: AnzeigeGroesse) -> Font { Stil.anzeige(g).font }
}

/// Navigation bar titles in Archivo (large: 200 · 34, inline: 350 · 17),
/// set once at launch through the UIKit appearance, so the system keeps
/// the large title, its collapse and its glass.
@MainActor
public enum NurVoiceAppearance {
    public static func einrichten() {
        // the settings tab's badge in signal orange, its figure in ink
        let badge = UITabBarItem.appearance()
        badge.badgeColor = UIT.signal
        badge.setBadgeTextAttributes([.foregroundColor: UIT.onSignal], for: .normal)
        let nav = UINavigationBar.appearance()
        if let gross = UIFont(name: Schrift.archivo200, size: 34) {
            nav.largeTitleTextAttributes = [
                .font: UIFontMetrics(forTextStyle: .largeTitle).scaledFont(for: gross),
                .kern: -0.6,
                .foregroundColor: UIT.ink,
            ]
        }
        if let klein = UIFont(name: Schrift.archivo350, size: 17) {
            nav.titleTextAttributes = [
                .font: UIFontMetrics(forTextStyle: .headline).scaledFont(for: klein),
                .foregroundColor: UIT.ink,
            ]
        }
    }
}
