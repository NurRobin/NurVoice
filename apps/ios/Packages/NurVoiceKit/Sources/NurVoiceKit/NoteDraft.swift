/// The note of a recording while it is typed, until it is written. It names
/// its recording itself, so that it can be written at any moment, above all
/// before the recording gets a new id.
public struct NoteDraft: Equatable, Sendable {
    private struct Pending: Equatable {
        var recording: String
        var text: String
    }

    private var pending: Pending?

    public init() {}

    public func waits(for recording: String) -> Bool { pending?.recording == recording }

    /// The text as it stands now. One that equals `saved` needs no writing.
    public mutating func type(_ text: String, saved: String, recording: String) {
        if text != saved {
            pending = Pending(recording: recording, text: text)
        } else if waits(for: recording) {
            pending = nil
        }
    }

    /// The recording has a new id.
    public mutating func move(from old: String, to new: String) {
        if waits(for: old) { pending?.recording = new }
    }

    /// Hands the note of `recording` (`nil`: an empty one) to `write`, if it
    /// waits. It keeps waiting when that fails.
    public mutating func save(of recording: String, _ write: (String?) throws -> Void) rethrows {
        guard let p = pending, p.recording == recording else { return }
        try write(p.text.isEmpty ? nil : p.text)
        pending = nil
    }
}
