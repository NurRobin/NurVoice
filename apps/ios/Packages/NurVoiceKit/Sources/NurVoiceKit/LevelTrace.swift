import Foundation

/// The level track of a recording as the turntable draws it: peak levels in
/// bins of 100 ms (ten a second), newest last. Only the last two minutes
/// are kept, a fixed number of points however long the recording was: the
/// spiral writes at most its last 75 s (five turns at 24° a second), the
/// other pictures 15 s, so nothing visible is lost by it.
///
/// A trace is kept on disk (one byte a value, about 1.2 KB) so the disc
/// stands with its picture after the app was in the background, locked or
/// restarted, without reading the audio first.
public struct LevelTrace: Codable, Equatable, Sendable {
    public static let fileName = "last-trace.json"
    /// Values a second.
    public static let rate: Double = 10
    public static let binMs: Double = 1000 / rate
    /// Two minutes: the most the pictures can show.
    public static let capacity = 1200

    /// The recording (its journal) the trace belongs to.
    public var journal: UUID
    /// Recorded time at the end of the trace, in milliseconds.
    public var lengthMs: UInt64
    /// Marks in seconds of recorded time.
    public var marks: [Double]
    /// One byte per value: the square root of the level (what the eye reads
    /// as loudness), so quiet passages keep their resolution.
    private var packed: Data

    public init(journal: UUID, lengthMs: UInt64, levels: [Float], marks: [Double] = []) {
        self.journal = journal
        self.lengthMs = lengthMs
        // marks older than the trace cannot be seen on the disc
        let from = Double(lengthMs) / 1000 - Double(min(levels.count, Self.capacity)) / Self.rate
        self.marks = marks.filter { $0 >= from }
        packed = Data(levels.suffix(Self.capacity).map(Self.pack))
    }

    /// The levels, 0…1 linear, newest last.
    public var levels: [Float] {
        packed.map(Self.unpack)
    }

    static func pack(_ level: Float) -> UInt8 {
        let v = level.isFinite ? min(1, max(0, level)) : 0
        return UInt8((v.squareRoot() * 255).rounded())
    }

    static func unpack(_ byte: UInt8) -> Float {
        let v = Float(byte) / 255
        return v * v
    }

    /// The older levels followed by the newer ones, cut to the newest
    /// `capacity`: what a trace rebuilt from the audio and the levels
    /// collected live since then make together.
    public static func joined(_ older: [Float], _ newer: [Float]) -> [Float] {
        Array((older + newer).suffix(capacity))
    }

    /// How far the live collection may lag behind the recorded time before
    /// it counts as a gap (a timer tick is 100 ms; this leaves room for jitter).
    public static let gapToleranceMs: UInt64 = 300

    /// A track rebuilt from the audio, completed with what was collected
    /// live: per bin the louder of the two (the audio may be unreadable in
    /// places, the live values may be missing in others), both ending at the
    /// same moment, followed by `newer`, what came in after the audio was
    /// read. Cut to the newest `capacity`.
    public static func merged(recomputed: [Float], live: [Float], newer: [Float]) -> [Float] {
        var out = recomputed
        let offset = live.count - recomputed.count
        for i in out.indices {
            let j = i + offset
            if j >= 0, j < live.count, live[j] > out[i] { out[i] = live[j] }
        }
        return joined(out, newer)
    }

    /// Whether the live collection missed time: the recorded time has run
    /// on beyond what was collected. Measured in time, not in values, so it
    /// also holds once the trace is full and drops its oldest values.
    public static func hasGap(collectedMs: UInt64, recordedMs: UInt64) -> Bool {
        recordedMs > collectedMs && recordedMs - collectedMs > gapToleranceMs
    }

    /// One segment file to read for a trace, on the recorded time line.
    public struct Source: Equatable, Sendable {
        public let file: String
        /// Where the segment starts, in ms of recorded time (pauses of a call not counted).
        public let offsetMs: Double
        public let durationMs: Double
    }

    /// The segment files that reach into the trace's window (the last
    /// `capacity` bins before `recordedMs`), laid one after the other on the
    /// recorded time line. A segment that ended before the window is left
    /// out, so a long recording reads at most two minutes of audio. The
    /// segment still open takes the time up to `recordedMs`.
    public static func sources(journal: RecordingJournal, recordedMs: UInt64) -> [Source] {
        let windowStart = LevelBins(endMs: recordedMs).startMs
        var out: [Source] = []
        var pos = 0.0
        for piece in journal.pieces {
            for seg in piece.segments {
                let duration: Double
                if let closed = seg.closedMs {
                    duration = closed > seg.startedMs ? Double(closed - seg.startedMs) : 0
                } else {
                    duration = max(0, Double(recordedMs) - pos)
                }
                if pos + duration > windowStart, duration > 0 {
                    out.append(Source(file: seg.file, offsetMs: pos, durationMs: duration))
                }
                pos += duration
            }
        }
        return out
    }

    // MARK: - On disk

    public static func load(from url: URL) -> LevelTrace? {
        guard let data = try? Data(contentsOf: url) else { return nil }
        return try? JSONDecoder().decode(LevelTrace.self, from: data)
    }

    public func save(to url: URL) throws {
        try JSONEncoder().encode(self).write(to: url, options: [.atomic])
    }

    public static func clear(at url: URL) {
        try? FileManager.default.removeItem(at: url)
    }
}

/// Collects peaks of decoded audio into the bins of a trace. The window
/// ends at `endMs` of recorded time and reaches back at most `capacity`
/// bins; what lies before it is ignored.
public struct LevelBins: Sendable {
    /// Where the window starts, in ms of recorded time.
    public let startMs: Double
    private var values: [Float]

    public init(endMs: UInt64, count: Int = LevelTrace.capacity) {
        let n = max(1, min(count, LevelTrace.capacity))
        values = [Float](repeating: 0, count: n)
        // whole bins, the last one ending at `endMs` (rounded up)
        let bins = Int((Double(endMs) / LevelTrace.binMs).rounded(.up))
        startMs = Double(max(0, bins - n)) * LevelTrace.binMs
        used = min(n, bins)
    }

    private let used: Int

    /// Notes a peak (0…1) heard at `ms` of recorded time.
    public mutating func add(peak: Float, atMs ms: Double) {
        guard ms >= startMs else { return }
        let i = Int((ms - startMs) / LevelTrace.binMs)
        guard i >= 0, i < values.count else { return }
        heard = true
        if peak > values[i] { values[i] = peak }
    }

    /// Whether anything was heard at all (a file that cannot be read adds
    /// nothing; its bins are silence only for lack of audio).
    public private(set) var heard = false

    /// The bins that lie within the recording, oldest first.
    public var levels: [Float] {
        Array(values.prefix(used))
    }
}
