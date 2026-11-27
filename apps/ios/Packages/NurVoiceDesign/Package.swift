// swift-tools-version: 6.0
// The NurVoice look for SwiftUI: the desktop app's tokens (colours, type,
// spacing, radii, motion, haptics) and its building blocks (LED, key cap,
// switch, options, readout, section, rows, band, level track). Used by the
// app and by the widget extension (widgets, Live Activity). The fonts are
// not in here: the app and the widget extension bundle them (UIAppFonts).
import PackageDescription

let package = Package(
    name: "NurVoiceDesign",
    platforms: [.iOS("26.0")],
    products: [
        .library(name: "NurVoiceDesign", targets: ["NurVoiceDesign"]),
    ],
    targets: [
        .target(name: "NurVoiceDesign"),
    ],
    swiftLanguageModes: [.v6]
)
