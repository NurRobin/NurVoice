import Foundation
import LocalAuthentication
import Observation

/// Face ID (or the device passcode) before the archive is shown. The lock
/// closes when the app leaves the foreground; the lock cover sits in a
/// window of its own above every sheet (`LockWindow`), so the app switcher
/// snapshot and anything a deep link or Siri opens show nothing.
@MainActor
@Observable
final class AppLock {
    private(set) var isLocked = false
    private(set) var failed: String?
    @ObservationIgnored var enabled: () -> Bool = { false }
    /// Called once each time the lock opens (deferred deep links run here).
    @ObservationIgnored var onUnlock: () -> Void = {}

    func lockIfEnabled() {
        if enabled() { close() }
    }

    func close() {
        isLocked = true
    }

    func unlock() async {
        guard isLocked else { return }
        let ctx = LAContext()
        ctx.localizedCancelTitle = String(localized: "Cancel")
        var err: NSError?
        guard ctx.canEvaluatePolicy(.deviceOwnerAuthentication, error: &err) else {
            // No passcode on the device: nothing to unlock with.
            opened()
            return
        }
        do {
            if try await ctx.evaluatePolicy(.deviceOwnerAuthentication, localizedReason: String(localized: "Unlock NurVoice")) {
                failed = nil
                opened()
            }
        } catch {
            failed = error.localizedDescription
        }
    }

    private func opened() {
        guard isLocked else { return }
        isLocked = false
        onUnlock()
    }
}

/// An action that needs the app unlocked was asked for while it is locked.
struct AppLockedError: LocalizedError {
    var errorDescription: String? { String(localized: "NurVoice is locked. Please unlock it first.") }
}
