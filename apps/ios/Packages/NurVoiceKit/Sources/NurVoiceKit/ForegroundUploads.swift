import Foundation

/// Uploads the app runs itself in the foreground (`uploadNow`, the only way
/// over iroh), by queue id. The core sets such an item to "uploading" before
/// the network call, but the app hears of the call only when it returns, so
/// the app remembers the run itself. There is no byte count on this way:
/// the cloud pulses and the disc shows no percentage.
public struct ForegroundUploads: Equatable, Sendable {
    public private(set) var ids: Set<Int64> = []

    public init() {}

    public func isRunning(_ id: Int64) -> Bool { ids.contains(id) }

    public mutating func begin(_ id: Int64) { ids.insert(id) }

    public mutating func end(_ id: Int64) { ids.remove(id) }

    /// Forgets runs whose item is not waiting for its upload any more.
    public mutating func keepOnly(waiting items: [(id: Int64, stage: StageKey)]) {
        let waiting = Set(items.filter { $0.stage.isOpen && $0.stage <= .uploading }.map(\.id))
        ids.formIntersection(waiting)
    }

    /// The stage to show for an item: uploading while its run is going,
    /// even when the core still has it as recorded.
    public func shownStage(of id: Int64, _ stage: StageKey) -> StageKey {
        ids.contains(id) && stage.isOpen && stage <= .uploading ? .uploading : stage
    }
}
