import NurVoiceDesign
import NurVoiceKit
import SwiftUI

@main
struct NurVoiceApp: App {
    @UIApplicationDelegateAdaptor(AppDelegate.self) private var delegate
    @Environment(\.scenePhase) private var phase
    @State private var model = AppModel.shared

    init() {
        NurVoiceAppearance.einrichten()
    }

    var body: some Scene {
        WindowGroup {
            RootView()
                .environment(model)
                .environment(model.recorder)
                .environment(model.radioMic)
                .onOpenURL { url in handle(url) }
        }
        .onChange(of: phase) { _, new in
            switch new {
            case .active: model.didBecomeActive()
            case .background: model.didEnterBackground()
            default: break
            }
        }
    }

    /// See `DeepLink` for the links; while the app is locked they wait in
    /// the model until it is unlocked.
    private func handle(_ url: URL) {
        guard let link = DeepLink(url: url) else { return }
        model.open(link)
    }
}
