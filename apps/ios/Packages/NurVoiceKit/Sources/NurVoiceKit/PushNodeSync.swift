/// Serialize updates to the PC's push target. In particular an older PUT
/// must not finish after the PUT that clears the target on opt-out.
@MainActor
public final class PushNodeSync {
    private var confirmedClear: String?
    private var sending = false
    private var refreshAgain = false

    public init() {}

    public func refresh(settings: () -> AppSettings, activeNode: () -> String?,
                        send: @MainActor (String?, String?) async -> Bool) async {
        refreshAgain = true
        guard !sending else { return }
        sending = true
        defer { sending = false }
        while refreshAgain {
            refreshAgain = false
            let s = settings()
            if s.pushActive {
                confirmedClear = nil
                if let handle = s.currentPushHandle { _ = await send(handle, s.effectiveConnectURL) }
            } else {
                // The persisted opt-out is the retry intent, even if the only
                // local credential is already in the legacy cleanup queue.
                let node = activeNode()
                if let node, confirmedClear == node { continue }
                if await send(nil, nil), node == activeNode() { confirmedClear = node }
            }
        }
    }
}
