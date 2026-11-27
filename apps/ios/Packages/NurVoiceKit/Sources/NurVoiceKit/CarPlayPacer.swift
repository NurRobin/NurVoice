import Foundation

/// Paces the state changes of a CarPlay voice-control template.
///
/// The head unit drops a state activation that follows the previous one
/// within about half a second, keeps showing the old state, and sends the
/// next tap to the old state's button. So activations keep a minimum gap;
/// a change asked for too early waits, and if more changes come while it
/// waits, the last one wins. The target is stored as asked for and never
/// recomputed when the delayed activation fires.
public struct ActivationPacer: Sendable, Equatable {
    public enum Decision: Sendable, Equatable {
        /// Activate this state now.
        case activate(String)
        /// Call ``fire(at:)`` after this many seconds.
        case wait(Double)
        /// Nothing to do (already shown, or a fire is already scheduled).
        case none
    }

    public let minimumGap: Double
    public private(set) var shown: String?
    public private(set) var pending: String?
    public private(set) var lastActivation: Double?
    public private(set) var scheduled = false

    public init(minimumGap: Double = 0.7) {
        self.minimumGap = minimumGap
    }

    /// Asks for `target` at monotonic time `now` (seconds).
    public mutating func request(_ target: String, at now: Double) -> Decision {
        if scheduled {
            pending = target == shown ? nil : target
            return .none
        }
        guard target != shown else { return .none }
        if let last = lastActivation, now - last < minimumGap {
            pending = target
            scheduled = true
            return .wait(minimumGap - (now - last))
        }
        activate(target, at: now)
        return .activate(target)
    }

    /// The scheduled moment came; returns the state to activate, if any.
    public mutating func fire(at now: Double) -> String? {
        scheduled = false
        guard let p = pending else { return nil }
        pending = nil
        guard p != shown else { return nil }
        activate(p, at: now)
        return p
    }

    /// The template was replaced (new connection); nothing is shown.
    public mutating func reset() {
        shown = nil
        pending = nil
        scheduled = false
    }

    private mutating func activate(_ t: String, at now: Double) {
        shown = t
        lastActivation = now
    }
}
