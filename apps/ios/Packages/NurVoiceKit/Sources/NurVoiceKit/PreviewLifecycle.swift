import Foundation

/// How a preview run ended.
public enum PreviewOutcome: Equatable, Sendable {
    /// The preview transcript is in the archive.
    case saved
    /// Nothing to store: no text, or the PC's transcript was there first.
    case notNeeded
    /// Stopped on purpose (recording deleted, app ending the run).
    case cancelled
    /// The analysis or the storing failed.
    case failed
}

/// The lifecycle of the on-device preview, by recording.
///
/// `running` is true only while the speech analysis really computes, not
/// while the language asset is prepared or downloaded. Whatever way a run
/// ends (saved, nothing to store, error, cancel), the signal is off again;
/// only a real error leaves a mark in `failed`.
@MainActor
public final class PreviewLifecycle {
    public private(set) var running: Set<String> = [] {
        didSet { if oldValue != running { changed?() } }
    }
    public private(set) var failed: Set<String> = [] {
        didSet { if oldValue != failed { changed?() } }
    }
    /// Called after `running` or `failed` changed.
    public var changed: (() -> Void)?

    /// One pair per run, even when each piece starts its own analysis.
    public var station: ((String, PreviewOutcome?) -> Void)?
    private var started: Set<String> = []
    private var tasks: [String: Task<PreviewOutcome, Never>] = [:]

    public init() {}

    public func isRunning(_ recording: String) -> Bool { running.contains(recording) }

    /// Runs one preview. `transcribe` gets a callback it must call with
    /// `true` when the analysis starts and with `false` when it ends;
    /// `save` stores the result and says whether it did (the core refuses
    /// it once the PC's transcript is there).
    @discardableResult
    public func run<Lines: Sendable>(
        recording: String,
        transcribe: @escaping @Sendable (_ analysis: @escaping @MainActor @Sendable (Bool) -> Void) async throws -> Lines,
        save: @escaping @MainActor @Sendable (Lines) throws -> Bool
    ) async -> PreviewOutcome {
        if let existing = tasks[recording] { return await existing.value }
        failed.remove(recording)
        let task = Task { @MainActor [weak self] () -> PreviewOutcome in
            defer { self?.running.remove(recording) }
            do {
                let lines = try await transcribe { on in
                    // a cancelled run does not light the signal again
                    if on, !Task.isCancelled {
                        if self?.started.insert(recording).inserted == true { self?.station?(recording, nil) }
                        self?.running.insert(recording)
                    }
                    else if !on { self?.running.remove(recording) }
                }
                try Task.checkCancellation()
                return try save(lines) ? .saved : .notNeeded
            } catch is CancellationError {
                return .cancelled
            } catch {
                if Task.isCancelled { return .cancelled }
                self?.failed.insert(recording)
                return .failed
            }
        }
        tasks[recording] = task
        let outcome = await task.value
        tasks[recording] = nil
        started.remove(recording)
        station?(recording, outcome)
        return outcome
    }

    /// Stops the run of a recording; its signal and error mark go at once.
    public func cancel(_ recording: String) {
        tasks[recording]?.cancel()
        running.remove(recording)
        failed.remove(recording)
    }

    public func cancelAll() {
        for id in Array(tasks.keys) { cancel(id) }
    }
}
