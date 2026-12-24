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
    /// The present id of each recording a run began with.
    private var names: [String: String] = [:]

    public init() {}

    public func isRunning(_ recording: String) -> Bool { running.contains(recording) }

    /// The id the recording of a run has now.
    public func current(_ recording: String) -> String { names[recording] ?? recording }

    /// A recording got another id: its run and its marks go on with it.
    public func rename(_ old: String, to new: String) {
        for (start, name) in names where name == old { names[start] = new }
        if let task = tasks.removeValue(forKey: old) { tasks[new] = task }
        if started.remove(old) != nil { started.insert(new) }
        if running.contains(old) { running = running.subtracting([old]).union([new]) }
        if failed.contains(old) { failed = failed.subtracting([old]).union([new]) }
    }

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
        names[recording] = recording
        let task = Task { @MainActor [weak self] () -> PreviewOutcome in
            @MainActor func now() -> String { self?.current(recording) ?? recording }
            defer { self?.running.remove(now()) }
            do {
                let lines = try await transcribe { on in
                    let recording = now()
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
                self?.failed.insert(now())
                return .failed
            }
        }
        tasks[recording] = task
        let outcome = await task.value
        let last = current(recording)
        names[recording] = nil
        tasks[last] = nil
        started.remove(last)
        station?(last, outcome)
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
