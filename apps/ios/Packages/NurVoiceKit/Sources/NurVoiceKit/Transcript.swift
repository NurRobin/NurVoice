import Foundation

/// A timed line of a transcript as the player shows it.
public struct TimedLine: Sendable, Equatable, Hashable {
    public var startMs: UInt64
    public var endMs: UInt64
    public var text: String
    public var speaker: UInt32?

    public init(startMs: UInt64, endMs: UInt64, text: String, speaker: UInt32? = nil) {
        self.startMs = startMs
        self.endMs = endMs
        self.text = text
        self.speaker = speaker
    }
}

/// Finds the line that is being spoken at a playback position, for
/// following along. Lines are sorted by start; in a gap the previous line
/// stays highlighted so the view does not flicker.
public struct TranscriptFollower: Sendable {
    public let lines: [TimedLine]

    public init(lines: [TimedLine]) {
        self.lines = lines.sorted { $0.startMs < $1.startMs }
    }

    /// Index of the line at `ms`, or `nil` before the first one.
    public func index(at ms: UInt64) -> Int? {
        var lo = 0
        var hi = lines.count
        // first line with startMs > ms
        while lo < hi {
            let mid = (lo + hi) / 2
            if lines[mid].startMs <= ms { lo = mid + 1 } else { hi = mid }
        }
        return lo == 0 ? nil : lo - 1
    }

    /// Where the player jumps when a line is tapped: a little before its
    /// start, so the first word is not cut.
    public func seekTarget(for index: Int, leadMs: UInt64 = 150) -> UInt64 {
        let s = lines[index].startMs
        return s > leadMs ? s - leadMs : 0
    }
}

/// Speaker labels: the name set by the user, else "Speaker n" (1-based).
public enum SpeakerLabel {
    public static func label(for speaker: UInt32?, names: [UInt32: String]) -> String? {
        guard let s = speaker else { return nil }
        if let n = names[s], !n.trimmingCharacters(in: .whitespaces).isEmpty { return n }
        return tr("Speaker %lld", Int(s) + 1)
    }
}

/// A recognized word or phrase with its time, as Apple's speech
/// recognizer reports it (one attributed run with an audio time range).
public struct TimedWord: Sendable, Equatable {
    public var startMs: UInt64
    public var endMs: UInt64
    public var text: String

    public init(startMs: UInt64, endMs: UInt64, text: String) {
        self.startMs = startMs
        self.endMs = endMs
        self.text = text
    }
}

/// Joins timed words into sentence lines for the preview transcript, so
/// tapping a sentence in the player jumps to it.
public enum SentenceBuilder {
    /// Ends a sentence at `.`, `!`, `?` or `…` at the end of a word, at a
    /// pause of at least `pauseMs`, or once a line grows beyond `maxMs`.
    public static func lines(
        from words: [TimedWord],
        pauseMs: UInt64 = 1_200,
        maxMs: UInt64 = 20_000
    ) -> [TimedLine] {
        var out: [TimedLine] = []
        var current: [TimedWord] = []

        func flush() {
            guard let first = current.first, let last = current.last else { return }
            let text = join(current.map(\.text))
            if !text.isEmpty {
                out.append(TimedLine(startMs: first.startMs, endMs: last.endMs, text: text))
            }
            current.removeAll()
        }

        for w in words {
            if let last = current.last {
                let gap = w.startMs > last.endMs ? w.startMs - last.endMs : 0
                let length = w.endMs > (current.first?.startMs ?? w.startMs) ? w.endMs - current.first!.startMs : 0
                if gap >= pauseMs || length > maxMs { flush() }
            }
            current.append(w)
            let t = w.text.trimmingCharacters(in: .whitespaces)
            if let c = t.last, ".!?…".contains(c) { flush() }
        }
        flush()
        return out
    }

    /// Joins word texts. Runs from the recognizer usually carry their own
    /// leading space; plain words get one between them.
    static func join(_ parts: [String]) -> String {
        var s = ""
        for p in parts {
            if s.isEmpty || p.hasPrefix(" ") || s.hasSuffix(" ") || p.first.map({ ",.!?…:;".contains($0) }) == true {
                s += p
            } else {
                s += " " + p
            }
        }
        return s.trimmingCharacters(in: .whitespaces)
    }
}
