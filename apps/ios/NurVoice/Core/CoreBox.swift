import Foundation

/// The open core, readable from any thread. URLSession delegates and
/// background tasks run off the main actor and must see a core that the
/// settings screen may have reopened in the meantime.
final class CoreBox: @unchecked Sendable {
    private let lock = NSLock()
    private var value: NurVoiceCore?

    var core: NurVoiceCore? {
        lock.lock()
        defer { lock.unlock() }
        return value
    }

    func set(_ core: NurVoiceCore?) {
        lock.lock()
        value = core
        lock.unlock()
    }
}
