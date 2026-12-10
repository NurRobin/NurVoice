import XCTest
@testable import NurVoiceKit

final class LevelTraceTests: XCTestCase {
    private let id = UUID()

    func testKeepsOnlyTheNewestCapacityValues() {
        let levels = (0..<3000).map { Float($0 % 100) / 100 }
        let t = LevelTrace(journal: id, lengthMs: 300_000, levels: levels)
        XCTAssertEqual(t.levels.count, LevelTrace.capacity)
        // the last value is the last one given
        XCTAssertEqual(t.levels.last ?? -1, levels.last ?? -2, accuracy: 0.01)
    }

    func testPackingKeepsQuietLevelsApart() {
        let t = LevelTrace(journal: id, lengthMs: 1000, levels: [0, 0.001, 0.01, 0.1, 0.5, 1])
        let l = t.levels
        XCTAssertEqual(l[0], 0)
        XCTAssertEqual(l[5], 1, accuracy: 0.001)
        // each step stays visible, also at the bottom
        for i in 1..<l.count { XCTAssertGreaterThan(l[i], l[i - 1]) }
        XCTAssertEqual(l[3], 0.1, accuracy: 0.02)
    }

    func testBadValuesBecomeSilence() {
        let t = LevelTrace(journal: id, lengthMs: 400, levels: [.nan, -1, 7, .infinity])
        XCTAssertEqual(t.levels, [0, 0, 1, 0])
    }

    func testStaysSmall() throws {
        let t = LevelTrace(journal: id, lengthMs: 900_000, levels: [Float](repeating: 0.3, count: 5000))
        let data = try JSONEncoder().encode(t)
        XCTAssertLessThan(data.count, 2200)
    }

    func testMarksOlderThanTheTraceAreDropped() {
        // 100 values = 10 s of trace ending at 60 s
        let t = LevelTrace(journal: id, lengthMs: 60_000, levels: [Float](repeating: 0.2, count: 100),
                           marks: [3, 49.9, 50, 59])
        XCTAssertEqual(t.marks, [50, 59])
    }

    func testSurvivesTheDisk() throws {
        let url = FileManager.default.temporaryDirectory.appendingPathComponent("trace-\(UUID()).json")
        defer { LevelTrace.clear(at: url) }
        let t = LevelTrace(journal: id, lengthMs: 12_300, levels: (0..<123).map { Float($0) / 123 }, marks: [4.5])
        try t.save(to: url)
        XCTAssertEqual(LevelTrace.load(from: url), t)
        LevelTrace.clear(at: url)
        XCTAssertNil(LevelTrace.load(from: url))
    }

    func testBrokenFileIsNothing() throws {
        let url = FileManager.default.temporaryDirectory.appendingPathComponent("trace-\(UUID()).json")
        defer { LevelTrace.clear(at: url) }
        try Data("{".utf8).write(to: url)
        XCTAssertNil(LevelTrace.load(from: url))
    }

    func testJoinedCutsToTheNewest() {
        let old = [Float](repeating: 0.1, count: 1190)
        let new = [Float](repeating: 0.9, count: 30)
        let j = LevelTrace.joined(old, new)
        XCTAssertEqual(j.count, LevelTrace.capacity)
        XCTAssertEqual(j.suffix(30), new[...])
        XCTAssertEqual(j[0], 0.1)
    }

    func testGapIsMeasuredInTime() {
        XCTAssertFalse(LevelTrace.hasGap(collectedMs: 30_000, recordedMs: 30_000))
        XCTAssertFalse(LevelTrace.hasGap(collectedMs: 29_750, recordedMs: 30_000))
        XCTAssertTrue(LevelTrace.hasGap(collectedMs: 29_000, recordedMs: 30_000))
        // long after the trace is full the same holds: it is about time, not values
        XCTAssertTrue(LevelTrace.hasGap(collectedMs: 3_000_000, recordedMs: 3_600_000))
        XCTAssertFalse(LevelTrace.hasGap(collectedMs: 3_600_000, recordedMs: 3_600_100))
        // a pause (call): the recorded time stands, nothing is missed
        XCTAssertFalse(LevelTrace.hasGap(collectedMs: 30_000, recordedMs: 29_900))
    }

    // MARK: - merge

    func testMergeTakesTheLouderBinAndKeepsLiveWhereAudioIsSilent() {
        // the audio could not be read for the last two bins: live values stand there
        let alt: [Float] = [0.5, 0.1, 0, 0]
        let live: [Float] = [0.3, 0.4, 0.2, 0.6]
        let m = LevelTrace.merged(recomputed: alt, live: live, newer: [0.9])
        XCTAssertEqual(m, [0.5, 0.4, 0.2, 0.6, 0.9])
    }

    func testMergeAlignsAtTheEnd() {
        // live knows only the last two bins of a longer rebuilt track
        let m = LevelTrace.merged(recomputed: [0.1, 0.1, 0.1, 0.1], live: [0.7, 0.2], newer: [])
        XCTAssertEqual(m, [0.1, 0.1, 0.7, 0.2])
    }

    func testMergeWithoutLiveIsTheRecomputedTrack() {
        XCTAssertEqual(LevelTrace.merged(recomputed: [0.2, 0.3], live: [], newer: [0.4]), [0.2, 0.3, 0.4])
    }

    func testMergeCutsToCapacity() {
        let m = LevelTrace.merged(recomputed: [Float](repeating: 0.1, count: 1200), live: [], newer: [0.5, 0.5])
        XCTAssertEqual(m.count, LevelTrace.capacity)
        XCTAssertEqual(m.last, 0.5)
    }

    func testBinsKnowWhenNothingWasHeard() {
        var b = LevelBins(endMs: 1000)
        XCTAssertFalse(b.heard)
        b.add(peak: 0, atMs: 50)
        XCTAssertTrue(b.heard)
        var late = LevelBins(endMs: 600_000)
        late.add(peak: 1, atMs: 1000)   // before the window
        XCTAssertFalse(late.heard)
    }

    // MARK: - sources

    private func journal(pieces: [[(start: UInt64, closed: UInt64?)]]) -> RecordingJournal {
        var j = RecordingJournal(id: id, kind: .note, startedMs: 0)
        for (i, segs) in pieces.enumerated() {
            var p = RecordingJournal.Piece(index: i, startedMs: segs[0].start)
            for (n, s) in segs.enumerated() {
                p.segments.append(.init(file: RecordingJournal.segmentFile(piece: i, segment: n, ext: "aac"),
                                        startedMs: s.start, closedMs: s.closed))
            }
            j.pieces.append(p)
        }
        return j
    }

    func testSourcesLayOutSegmentsAndTakeTheOpenOneToTheEnd() {
        let j = journal(pieces: [[(0, 30_000), (30_000, 60_000), (60_000, nil)]])
        let s = LevelTrace.sources(journal: j, recordedMs: 75_000)
        XCTAssertEqual(s.map(\.offsetMs), [0, 30_000, 60_000])
        XCTAssertEqual(s.map(\.durationMs), [30_000, 30_000, 15_000])
        XCTAssertEqual(s[2].file, "p00-s0002.aac")
    }

    func testSourcesSkipSegmentsBeforeTheWindow() {
        // five minutes: the window is the last two (180 s…300 s)
        var segs: [(start: UInt64, closed: UInt64?)] = []
        for i in 0..<10 {
            let start = UInt64(i) * 30_000
            segs.append((start, i == 9 ? nil : start + 30_000))
        }
        let s = LevelTrace.sources(journal: journal(pieces: [segs]), recordedMs: 300_000)
        // segments 0…5 end at or before 180 s
        XCTAssertEqual(s.first?.offsetMs, 180_000)
        XCTAssertEqual(s.count, 4)
        XCTAssertEqual(s.last?.durationMs, 30_000)
    }

    func testSourcesCountRecordedTimeNotWallClockAcrossPieces() {
        // a call between 20 s and 50 s of wall time: the second piece follows at 20 s of recorded time
        let j = journal(pieces: [[(0, 20_000)], [(50_000, nil)]])
        let s = LevelTrace.sources(journal: j, recordedMs: 35_000)
        XCTAssertEqual(s.map(\.offsetMs), [0, 20_000])
        XCTAssertEqual(s.map(\.durationMs), [20_000, 15_000])
    }

    func testSourcesIgnoreEmptyAndBackwardsSegments() {
        let j = journal(pieces: [[(5_000, 5_000), (5_000, 4_000), (5_000, nil)]])
        let s = LevelTrace.sources(journal: j, recordedMs: 8_000)
        XCTAssertEqual(s.count, 1)
        XCTAssertEqual(s[0].offsetMs, 0)
        XCTAssertEqual(s[0].durationMs, 8_000)
    }

    func testSourcesOfNothing() {
        XCTAssertEqual(LevelTrace.sources(journal: RecordingJournal(id: id, kind: .memo, startedMs: 0), recordedMs: 0), [])
    }

    // MARK: - bins

    func testBinsTakeTheLoudestPeakOfEach100Ms() {
        var b = LevelBins(endMs: 1000)
        b.add(peak: 0.2, atMs: 10)
        b.add(peak: 0.6, atMs: 90)
        b.add(peak: 0.4, atMs: 100)
        b.add(peak: 0.9, atMs: 999)
        let l = b.levels
        XCTAssertEqual(l.count, 10)
        XCTAssertEqual(l[0], 0.6)
        XCTAssertEqual(l[1], 0.4)
        XCTAssertEqual(l[9], 0.9)
    }

    func testBinsReachBackOnlyCapacity() {
        // ten minutes: the window is the last two
        var b = LevelBins(endMs: 600_000)
        XCTAssertEqual(b.startMs, 480_000)
        b.add(peak: 1, atMs: 100_000)
        b.add(peak: 0.5, atMs: 480_050)
        b.add(peak: 0.7, atMs: 599_999)
        XCTAssertEqual(b.levels.count, LevelTrace.capacity)
        XCTAssertEqual(b.levels.first, 0.5)
        XCTAssertEqual(b.levels.last, 0.7)
        XCTAssertFalse(b.levels.contains(1))
    }

    func testBinsOfAShortRecordingAreShort() {
        var b = LevelBins(endMs: 250)
        b.add(peak: 0.3, atMs: 249)
        b.add(peak: 0.8, atMs: 4000)
        XCTAssertEqual(b.levels, [0, 0, 0.3])
    }

    func testBinsOfNothing() {
        XCTAssertEqual(LevelBins(endMs: 0).levels, [])
    }
}
