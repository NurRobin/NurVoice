// swift-tools-version: 6.0
// Platform-free logic of the NurVoice iOS app: recording journal and
// timeline, queue texts, transcript follower, Connect requests, settings.
// Builds and tests on Linux (`swift test`); the app links it on iOS.
import PackageDescription

let package = Package(
    name: "NurVoiceKit",
    platforms: [.iOS("26.0"), .watchOS("26.0"), .macOS("26.0")],
    products: [
        .library(name: "NurVoiceKit", targets: ["NurVoiceKit"]),
    ],
    targets: [
        .target(name: "NurVoiceKit"),
        .testTarget(name: "NurVoiceKitTests", dependencies: ["NurVoiceKit"]),
    ],
    swiftLanguageModes: [.v6]
)
