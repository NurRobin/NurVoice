import Foundation
import Testing
@testable import NurVoiceKit

@Suite struct JournalTests {
    @Test func piecesAfterCallKeepTheirOffset() {
        var j = RecordingJournal(kind: .note, startedMs: 1_000)
        let first = j.beginPiece(at: 1_000, fileExtension: "m4a")
        #expect(first == "p00-s0000.m4a")
        let second = j.rotateSegment(at: 31_000, fileExtension: "m4a")
        #expect(second == "p00-s0001.m4a")
        j.addMarker(at: 40_000, label: "wichtig")
        // a call comes in
        j.closePiece(at: 45_000, interrupted: true)
        #expect(j.state == .interrupted)
        // and ends two minutes later
        let third = j.beginPiece(at: 165_000, fileExtension: "m4a")
        #expect(third == "p01-s0000.m4a")
        #expect(j.state == .recording)
        j.closePiece(at: 175_000, interrupted: false)

        #expect(j.pieces.count == 2)
        #expect(j.offsetMs(of: j.pieces[0]) == 0)
        #expect(j.offsetMs(of: j.pieces[1]) == 164_000)
        #expect(j.durationMs(now: 999_999) == 174_000)
        #expect(j.recordedMs(now: 999_999) == 44_000 + 10_000)
        #expect(j.markers == [RecordingJournal.Marker(atMs: 39_000, label: "wichtig")])
        #expect(j.piecesToAssemble.map(\.index) == [0, 1])
        #expect(j.pieces[0].segments.allSatisfy { $0.closedMs != nil })
    }

    @Test func rotateDoesNothingOnAClosedPiece() {
        var j = RecordingJournal(kind: .memo, startedMs: 0)
        j.beginPiece(at: 0, fileExtension: "m4a")
        j.closePiece(at: 10, interrupted: true)
        #expect(j.rotateSegment(at: 20, fileExtension: "m4a") == nil)
        #expect(j.pieces[0].segments.count == 1)
    }

    @Test func crashRecoveryStopsAtTheLastKnownWrite() {
        var j = RecordingJournal(kind: .memo, startedMs: 0)
        j.beginPiece(at: 0, fileExtension: "m4a")
        j.rotateSegment(at: 30_000, fileExtension: "m4a")
        // the app died while the second segment was open
        j.recoverAfterCrash()
        #expect(j.state == .stopped)
        #expect(j.pieces[0].closedMs == 30_000)
        // the open segment turns out unreadable
        j.dropSegment(piece: 0, file: "p00-s0001.m4a")
        #expect(j.pieces[0].segments.map(\.file) == ["p00-s0000.m4a"])
        j.dropSegment(piece: 0, file: "p00-s0000.m4a")
        #expect(j.pieces.isEmpty)
    }

    @Test func strayFilesAreAdopted() {
        var j = RecordingJournal(kind: .memo, startedMs: 0)
        j.beginPiece(at: 0, fileExtension: "m4a")
        j.rotateSegment(at: 30_000, fileExtension: "m4a")
        // the writer opened p00-s0002 and died before the journal was saved
        let added = j.adoptStrayFiles(["journal.json", "p00-s0000.m4a", "p00-s0001.m4a", "p00-s0002.m4a", "piece-00.m4a"])
        #expect(added)
        #expect(j.pieces[0].segments.map(\.file) == ["p00-s0000.m4a", "p00-s0001.m4a", "p00-s0002.m4a"])
        let again = j.adoptStrayFiles(["p00-s0002.m4a"])
        #expect(!again)
        // a segment of an unknown far piece is ignored
        let far = j.adoptStrayFiles(["p05-s0000.m4a"])
        #expect(!far)
        j.closePiece(at: 40_000, interrupted: true)
        let next = j.adoptStrayFiles(["p01-s0000.m4a"])
        #expect(next)
        #expect(j.pieces.count == 2 && j.pieces[1].startedMs == 40_000)
    }

    @Test func recoveryLeavesFinishedJournalsAlone() {
        var j = RecordingJournal(kind: .memo, startedMs: 0)
        j.beginPiece(at: 0, fileExtension: "m4a")
        j.closePiece(at: 5_000, interrupted: false)
        let before = j
        j.recoverAfterCrash()
        #expect(j == before)
    }

    @Test func storeRoundTripAndPending() throws {
        let root = FileManager.default.temporaryDirectory
            .appendingPathComponent("nvkit-\(UUID().uuidString)", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: root) }
        let store = JournalStore(root: root)

        var a = RecordingJournal(kind: .meeting, startedMs: 2_000)
        a.beginPiece(at: 2_000, fileExtension: "m4a")
        try store.create(a)
        var b = RecordingJournal(kind: .memo, startedMs: 1_000)
        b.state = .handedOver
        try store.create(b)
        // a folder whose journal is broken is reported, not deleted
        let broken = root.appendingPathComponent(UUID().uuidString.lowercased(), isDirectory: true)
        try FileManager.default.createDirectory(at: broken, withIntermediateDirectories: true)
        try Data("{".utf8).write(to: broken.appendingPathComponent(JournalStore.journalName))

        let (pending, unreadable) = store.pending()
        #expect(pending.map(\.id) == [a.id])
        #expect(pending.first == a)

        a.recording = "old"
        try store.save(a)
        store.replace(recording: "other", with: "wrong")
        store.replace(recording: "old", with: "new")
        #expect(try store.load(a.id).recording == "new")
        #expect(try store.load(b.id).recording == nil)
        #expect(unreadable.map(\.lastPathComponent) == [broken.lastPathComponent])

        a.urgent = true
        try store.save(a)
        #expect(try store.load(a.id).urgent)
        try store.remove(a.id)
        #expect(store.pending().journals.isEmpty)
    }

    @Test func segmentPolicy() {
        let p = SegmentPolicy(segmentMs: 30_000)
        #expect(!p.shouldRotate(segmentStartedMs: 1_000, now: 30_999))
        #expect(p.shouldRotate(segmentStartedMs: 1_000, now: 31_000))
        #expect(!p.shouldRotate(segmentStartedMs: 5_000, now: 1_000))
    }

    @Test func segmentsAreAdtsAndOldM4aSegmentsStillParse() {
        var j = RecordingJournal(kind: .note, startedMs: 0)
        #expect(j.beginPiece(at: 0, fileExtension: "aac") == "p00-s0000.aac")
        #expect(j.rotateSegment(at: 30_000, fileExtension: "aac") == "p00-s0001.aac")
        #expect(RecordingJournal.parseSegmentFile("p00-s0002.aac")?.segment == 2)
        #expect(RecordingJournal.parseSegmentFile("p01-s0000.m4a")?.piece == 1)
        // a stray segment the writer opened just before the crash
        let added = j.adoptStrayFiles(["p00-s0000.aac", "p00-s0001.aac", "p00-s0002.aac"])
        #expect(added)
        #expect(j.pieces[0].segments.map(\.file) == ["p00-s0000.aac", "p00-s0001.aac", "p00-s0002.aac"])
    }

    @Test func crashRecoveryKeepsTheTrimmedOpenSegment() {
        var j = RecordingJournal(kind: .note, startedMs: 1_000)
        j.beginPiece(at: 1_000, fileExtension: "aac")
        j.rotateSegment(at: 31_000, fileExtension: "aac")
        // killed 12.4 s into the second segment; its complete frames hold 12 s
        j.endOpenSegment(piece: 0, file: "p00-s0001.aac", durationMs: 12_000)
        j.recoverAfterCrash()
        #expect(j.state == .stopped)
        #expect(j.pieces[0].closedMs == 43_000)
        #expect(j.durationMs(now: 999_999) == 42_000)
        // a closed segment keeps its end
        j.endOpenSegment(piece: 0, file: "p00-s0000.aac", durationMs: 1)
        #expect(j.pieces[0].segments[0].closedMs == 31_000)
    }
}

@Suite struct ADTSTests {
    /// `count` frames of `payload` bytes each at 48 kHz.
    private func frames(_ count: Int, payload: Int = 20) -> Data {
        var d = Data()
        for i in 0..<count {
            d.append(contentsOf: ADTS.header(payload: payload))
            d.append(contentsOf: [UInt8](repeating: UInt8(i & 0xFF), count: payload))
        }
        return d
    }

    @Test func completeFramesAreCounted() {
        let p = ADTS.completePrefix(frames(47))
        #expect(p.frames == 47)
        #expect(p.bytes == 47 * 27)
        // 47 × 1024 samples at 48 kHz
        #expect(p.durationMs == 47 * 1024 * 1000 / 48000)
    }

    @Test func aCutOffFrameIsLeftOut() {
        var d = frames(10)
        d.append(contentsOf: ADTS.header(payload: 300))
        d.append(contentsOf: [UInt8](repeating: 0, count: 120))
        let p = ADTS.completePrefix(d)
        #expect(p.frames == 10)
        #expect(p.bytes == 270)
    }

    @Test func aCutOffHeaderIsLeftOut() {
        var d = frames(3)
        d.append(contentsOf: ADTS.header(payload: 20).prefix(4))
        #expect(ADTS.completePrefix(d).bytes == 81)
    }

    @Test func noFrameNoAudio() {
        #expect(ADTS.completePrefix(Data([0x00, 0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06])).frames == 0)
        #expect(ADTS.completePrefix(Data()).frames == 0)
    }

    @Test func trimCutsTheFile() throws {
        let url = FileManager.default.temporaryDirectory.appendingPathComponent("adts-\(UUID().uuidString).aac")
        defer { try? FileManager.default.removeItem(at: url) }
        var d = frames(5)
        d.append(contentsOf: ADTS.header(payload: 50))
        d.append(contentsOf: [UInt8](repeating: 7, count: 10))
        try d.write(to: url)
        let p = try ADTS.trim(fileAt: url)
        #expect(p.frames == 5)
        #expect(try Data(contentsOf: url) == frames(5))
    }
}
