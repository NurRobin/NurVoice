import NurVoiceDesign
import SwiftUI
import UIKit

/// The lock cover in a window of its own, above the app's window and
/// everything presented on it (sheets, full-screen covers, alerts). A cover
/// drawn inside the root view would sit below a sheet opened by a deep
/// link, Siri or before the lock closed.
@MainActor
final class LockWindow {
    static let shared = LockWindow()

    private var window: UIWindow?
    private weak var previousKey: UIWindow?

    func update(visible: Bool, model: AppModel) {
        visible ? show(model: model) : hide()
    }

    private func show(model: AppModel) {
        if window != nil { return }
        let scenes = UIApplication.shared.connectedScenes.compactMap { $0 as? UIWindowScene }
        guard let scene = scenes.first(where: { $0.activationState == .foregroundActive })
            ?? scenes.first(where: { $0.activationState == .foregroundInactive })
            ?? scenes.first
        else { return }
        previousKey = scene.windows.first { $0.isKeyWindow }
        let w = UIWindow(windowScene: scene)
        w.windowLevel = .alert + 1
        let host = UIHostingController(rootView: LockCover(unlocksOnAppear: true).environment(model))
        host.view.backgroundColor = UIT.canvas
        w.rootViewController = host
        w.makeKeyAndVisible()
        window = w
    }

    private func hide() {
        guard let w = window else { return }
        w.isHidden = true
        window = nil
        previousKey?.makeKey()
        previousKey = nil
    }
}

/// What the locked app shows. Only the cover in the lock window asks for
/// Face ID by itself; the copy inside the root view (a fallback while the
/// window is not up yet, e.g. for the app switcher snapshot) only covers.
struct LockCover: View {
    @Environment(AppModel.self) private var model
    var unlocksOnAppear: Bool

    var body: some View {
        ZStack {
            Rectangle().fill(T.canvas).ignoresSafeArea()
            VStack(alignment: .leading, spacing: 16) {
                Zustand(.signal, String(localized: "locked"), tinte: true)
                Text(verbatim: "nurvoice.").nvStil(.titel).foregroundStyle(T.ink)
                if let f = model.lock.failed {
                    Text(f).nvStil(.fein).foregroundStyle(T.muted)
                }
                if model.lock.isLocked {
                    Taste(String(localized: "unlock"), art: .primary, breit: true) { Task { await model.lock.unlock() } }
                }
            }
            .padding(.horizontal, 32)
        }
        .task {
            if unlocksOnAppear { await model.lock.unlock() }
        }
    }
}
