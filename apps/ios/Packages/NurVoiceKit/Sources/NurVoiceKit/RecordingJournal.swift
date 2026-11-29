import Foundation

/// The three kinds of recordings the app offers. Mirrors the core's
/// `RecordingKind` so this package stays free of the FFI module.
public enum RecordingKindKey: String, Codable, Sendable, CaseIterable, Identifiable {
    case memo
    case note
    case meeting

    public var id: String { rawValue }

    /// What the button says.
    public var title: String {
        switch self {
        case .memo: tr("Snippet")
        case .note: tr("Long note")
        case .meeting: tr("Conversation")
        }
    }

    public var systemImage: String {
        switch self {
        case .memo: "waveform"
        case .note: "note.text"
        case .meeting: "person.2.wave.2"
        }
    }
}

/// The crash-safe record of one recording while it is being made.
///
/// Audio is written in short segment files; a crash can only lose the
/// segment that was open. A phone call (or Siri, an alarm) closes the
/// current piece; when the interruption ends, a new piece of the same
/// recording starts. Every piece becomes one track in the core, with the
/// offset at which it started. The journal is rewritten atomically after
/// every change, so a relaunch finds exactly what is on disk.
public struct RecordingJournal: Codable, Sendable, Equatable, Identifiable {
    public enum State: String, Codable, Sendable {
        /// Audio is flowing into the open segment of the last piece.
        case recording
        /// An interruption closed the last piece; a new one follows when it ends.
        case interrupted
        /// The user stopped; pieces wait to be assembled and handed to the core.
        case stopped
        /// Everything is in the core; the folder may go.
        case handedOver
    }

    public struct Segment: Codable, Sendable, Equatable {
        /// File name inside the session folder.
        public var file: String
        public var startedMs: UInt64
        /// Set when the file was closed cleanly. An open segment after a
        /// crash may be unreadable and is checked before use.
        public var closedMs: UInt64?

        public init(file: String, startedMs: UInt64, closedMs: UInt64? = nil) {
            self.file = file
            self.startedMs = startedMs
            self.closedMs = closedMs
        }
    }

    public struct Piece: Codable, Sendable, Equatable {
        public var index: Int
        public var startedMs: UInt64
        public var closedMs: UInt64?
        public var segments: [Segment]
        /// The segments joined into one file (name in the session folder).
        public var assembled: String?
        /// Track id in the core once the piece was added.
        public var track: String?

        public init(index: Int, startedMs: UInt64) {
            self.index = index
            self.startedMs = startedMs
            self.segments = []
        }
    }

    public struct Marker: Codable, Sendable, Equatable {
        /// Milliseconds since the recording started (wall clock, so pauses
        /// by a call are part of the timeline).
        public var atMs: UInt64
        public var label: String?
        /// Marker id in the core once stored there.
        public var stored: String?

        public init(atMs: UInt64, label: String? = nil) {
            self.atMs = atMs
            self.label = label
        }
    }

    public var id: UUID
    public var kind: RecordingKindKey
    public var startedMs: UInt64
    public var state: State
    public var pieces: [Piece]
    public var markers: [Marker]
    /// The recording id in the core, once created.
    public var recording: String?
    /// Transcription asked for as "urgent".
    public var urgent: Bool
    /// Where the recording was started from (`app`, `action-button`, `widget`, `siri`, `control`).
    public var origin: String

    public init(id: UUID = UUID(), kind: RecordingKindKey, startedMs: UInt64, origin: String = "app") {
        self.id = id
        self.kind = kind
        self.startedMs = startedMs
        self.state = .recording
        self.pieces = []
        self.markers = []
        self.urgent = false
        self.origin = origin
    }

    // MARK: - Timeline

    /// Offset of a piece from the start of the recording.
    public func offsetMs(of piece: Piece) -> Int64 {
        Int64(piece.startedMs) - Int64(startedMs)
    }

    /// End of the recording as far as known: the last closed segment or
    /// piece, or `now` while recording.
    public func endMs(now: UInt64) -> UInt64 {
        var end = startedMs
        for p in pieces {
            if let c = p.closedMs {
                end = max(end, c)
            } else if let last = p.segments.last {
                end = max(end, last.closedMs ?? (state == .recording ? now : last.startedMs))
            }
        }
        if state == .recording { end = max(end, now) }
        return end
    }

    /// Duration in milliseconds, including gaps between pieces.
    public func durationMs(now: UInt64) -> UInt64 {
        endMs(now: now) - startedMs
    }

    /// Audio actually recorded, without the gaps.
    public func recordedMs(now: UInt64) -> UInt64 {
        pieces.reduce(0) { sum, p in
            let end = p.closedMs ?? p.segments.last?.closedMs ?? (state == .recording ? now : p.startedMs)
            return sum + (end > p.startedMs ? end - p.startedMs : 0)
        }
    }

    public var currentPiece: Piece? { pieces.last }

    // MARK: - Changes

    /// Starts a new piece (at the start or after an interruption) and
    /// returns the file name of its first segment.
    @discardableResult
    public mutating func beginPiece(at ms: UInt64, fileExtension: String) -> String {
        let index = pieces.count
        var piece = Piece(index: index, startedMs: ms)
        let file = Self.segmentFile(piece: index, segment: 0, ext: fileExtension)
        piece.segments.append(Segment(file: file, startedMs: ms))
        pieces.append(piece)
        state = .recording
        return file
    }

    /// Closes the open segment and opens the next one of the same piece.
    @discardableResult
    public mutating func rotateSegment(at ms: UInt64, fileExtension: String) -> String? {
        guard var piece = pieces.last, piece.closedMs == nil else { return nil }
        if let i = piece.segments.indices.last { piece.segments[i].closedMs = ms }
        let file = Self.segmentFile(piece: piece.index, segment: piece.segments.count, ext: fileExtension)
        piece.segments.append(Segment(file: file, startedMs: ms))
        pieces[pieces.count - 1] = piece
        return file
    }

    /// Closes the current piece (interruption or stop).
    public mutating func closePiece(at ms: UInt64, interrupted: Bool) {
        if var piece = pieces.last, piece.closedMs == nil {
            if let i = piece.segments.indices.last, piece.segments[i].closedMs == nil {
                piece.segments[i].closedMs = ms
            }
            piece.closedMs = ms
            pieces[pieces.count - 1] = piece
        }
        state = interrupted ? .interrupted : .stopped
    }

    /// Adds a marker at wall time `ms`.
    public mutating func addMarker(at ms: UInt64, label: String? = nil) {
        markers.append(Marker(atMs: ms >= startedMs ? ms - startedMs : 0, label: label))
    }

    /// After a crash: an open segment was found readable for `durationMs`
    /// (an ADTS segment trimmed to its complete frames), so it ends there
    /// instead of at its start.
    public mutating func endOpenSegment(piece index: Int, file: String, durationMs: UInt64) {
        guard let p = pieces.firstIndex(where: { $0.index == index }),
              let s = pieces[p].segments.firstIndex(where: { $0.file == file }),
              pieces[p].segments[s].closedMs == nil else { return }
        pieces[p].segments[s].closedMs = pieces[p].segments[s].startedMs + durationMs
    }

    /// After a crash: a journal still in `recording` or `interrupted` is
    /// stopped at the last moment something is known to have been written.
    /// Open segments stay listed; the app checks them and calls
    /// ``dropSegment(piece:file:)`` for one it cannot read.
    public mutating func recoverAfterCrash() {
        guard state == .recording || state == .interrupted else { return }
        for i in pieces.indices where pieces[i].closedMs == nil {
            let last = pieces[i].segments.last
            pieces[i].closedMs = last?.closedMs ?? last?.startedMs ?? pieces[i].startedMs
        }
        state = .stopped
    }

    /// The writer opens the next segment before the journal is saved; after
    /// a crash in between, a segment file exists that the journal does not
    /// list. This adds such files (named by ``segmentFile(piece:segment:ext:)``)
    /// to their piece, in order. Returns whether anything was added.
    @discardableResult
    public mutating func adoptStrayFiles(_ names: [String]) -> Bool {
        var added = false
        let known = Set(pieces.flatMap { $0.segments.map(\.file) })
        let parsed = names.compactMap(Self.parseSegmentFile).filter { !known.contains($0.name) }
        for f in parsed.sorted(by: { ($0.piece, $0.segment) < ($1.piece, $1.segment) }) {
            if let p = pieces.firstIndex(where: { $0.index == f.piece }) {
                let start = pieces[p].segments.last?.closedMs ?? pieces[p].segments.last?.startedMs ?? pieces[p].startedMs
                pieces[p].segments.append(Segment(file: f.name, startedMs: start))
                added = true
            } else if f.piece == pieces.count {
                // a new piece whose start was never saved: place it after the last one
                let start = pieces.last?.closedMs ?? startedMs
                var piece = Piece(index: f.piece, startedMs: start)
                piece.segments.append(Segment(file: f.name, startedMs: start))
                pieces.append(piece)
                added = true
            }
        }
        return added
    }

    static func parseSegmentFile(_ name: String) -> (name: String, piece: Int, segment: Int)? {
        // p00-s0001.aac (older builds: .m4a)
        guard name.hasPrefix("p"), let dash = name.firstIndex(of: "-"),
              let dot = name.firstIndex(of: ".") else { return nil }
        let pStr = name[name.index(after: name.startIndex)..<dash]
        let afterDash = name.index(after: dash)
        guard afterDash < dot, name[afterDash] == "s",
              let p = Int(pStr), let s = Int(name[name.index(after: afterDash)..<dot]) else { return nil }
        return (name, p, s)
    }

    /// Removes a segment that turned out unreadable; a piece left without
    /// segments is removed, too.
    public mutating func dropSegment(piece index: Int, file: String) {
        guard let p = pieces.firstIndex(where: { $0.index == index }) else { return }
        pieces[p].segments.removeAll { $0.file == file }
        if pieces[p].segments.isEmpty { pieces.remove(at: p) }
    }

    /// Pieces that still have to be joined into one file.
    public var piecesToAssemble: [Piece] {
        pieces.filter { $0.closedMs != nil && $0.assembled == nil && !$0.segments.isEmpty }
    }

    /// Pieces assembled but not yet in the core.
    public var piecesToHandOver: [Piece] {
        pieces.filter { $0.assembled != nil && $0.track == nil }
    }

    public var markersToStore: [Marker] {
        markers.filter { $0.stored == nil }
    }

    public static func segmentFile(piece: Int, segment: Int, ext: String) -> String {
        "p\(pad(piece, 2))-s\(pad(segment, 4)).\(ext)"
    }

    public static func assembledFile(piece: Int, ext: String) -> String {
        "piece-\(pad(piece, 2)).\(ext)"
    }

    private static func pad(_ n: Int, _ width: Int) -> String {
        let s = String(n)
        return s.count >= width ? s : String(repeating: "0", count: width - s.count) + s
    }
}

/// When to close a segment file and open the next: bounded loss on a crash
/// against the number of files.
public struct SegmentPolicy: Sendable, Equatable {
    public var segmentMs: UInt64

    public init(segmentMs: UInt64 = 30_000) {
        self.segmentMs = segmentMs
    }

    public func shouldRotate(segmentStartedMs: UInt64, now: UInt64) -> Bool {
        now >= segmentStartedMs && now - segmentStartedMs >= segmentMs
    }
}
