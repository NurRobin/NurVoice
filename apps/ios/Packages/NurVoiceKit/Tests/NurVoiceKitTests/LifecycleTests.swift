import XCTest
@testable import NurVoiceKit

/// What a run saw, written one step after the other.
private final class Seen: @unchecked Sendable {
    var preparation: Set<String>?
    var analysis: Set<String>?
}

@MainActor
final class PreviewLifecycleTests: XCTestCase {
    struct Boom: Error {}

    func testOneStartForAllPiecesAndNoFalseSuccess() async {
        let life = PreviewLifecycle()
        var events: [PreviewOutcome?] = []
        life.station = { _, outcome in events.append(outcome) }
        await life.run(recording: "piecewise") { analysis in
            for _ in 0..<3 {
                await analysis(true)
                await analysis(false)
            }
            return [String]()
        } save: { _ in false }
        XCTAssertEqual(events, [nil, .notNeeded])
    }

    func testSignalIsOnlyLitDuringAnalysisAndResetsOnSuccess() async {
        let life = PreviewLifecycle()
        let seen = Seen()
        let outcome = await life.run(recording: "r1") { analysis in
            // the language asset is prepared first: no signal yet
            seen.preparation = await life.running
            await analysis(true)
            seen.analysis = await life.running
            await analysis(false)
            return ["text"]
        } save: { _ in true }
        XCTAssertEqual(outcome, .saved)
        XCTAssertEqual(seen.preparation, [])
        XCTAssertEqual(seen.analysis, ["r1"])
        XCTAssertTrue(life.running.isEmpty)
        XCTAssertTrue(life.failed.isEmpty)
    }

    func testARunGoesOnUnderTheNewIdOfItsRecording() async {
        let life = PreviewLifecycle()
        var ended: [String] = []
        life.station = { recording, outcome in if outcome != nil { ended.append(recording) } }
        let seen = Seen()
        var saved: String?
        let outcome = await life.run(recording: "old") { analysis in
            await analysis(true)
            await life.rename("old", to: "new")
            seen.analysis = await life.running
            await analysis(false)
            return ["text"]
        } save: { _ in
            saved = life.current("old")
            return true
        }
        XCTAssertEqual(outcome, .saved)
        XCTAssertEqual(seen.analysis, ["new"])
        XCTAssertEqual(saved, "new")
        XCTAssertEqual(ended, ["new"])
        XCTAssertTrue(life.running.isEmpty)

        _ = await life.run(recording: "new") { (_) -> [String] in throw Boom() } save: { _ in true }
        life.rename("new", to: "newer")
        XCTAssertEqual(life.failed, ["newer"])
    }

    func testSignalResetsOnErrorAndMarksFailure() async {
        let life = PreviewLifecycle()
        let outcome = await life.run(recording: "r1") { (analysis) -> [String] in
            await analysis(true)
            throw Boom()
        } save: { _ in true }
        XCTAssertEqual(outcome, .failed)
        XCTAssertTrue(life.running.isEmpty)
        XCTAssertEqual(life.failed, ["r1"])
    }

    func testErrorBeforeAnalysisNeverLightsSignal() async {
        let life = PreviewLifecycle()
        var seen: [Set<String>] = []
        life.changed = { seen.append(life.running) }
        let outcome = await life.run(recording: "r1") { (_) -> [String] in throw Boom() } save: { _ in true }
        XCTAssertEqual(outcome, .failed)
        XCTAssertFalse(seen.contains(["r1"]))
    }

    func testSignalResetsOnCancelWithoutFailure() async {
        let life = PreviewLifecycle()
        let run = Task { @MainActor in
            await life.run(recording: "r1") { analysis in
                await analysis(true)
                // the analysis runs until it is cancelled
                try await Task.sleep(for: .seconds(60))
                await analysis(false)
                return ["late"]
            } save: { _ in
                XCTFail("a cancelled run stores nothing")
                return true
            }
        }
        while life.running.isEmpty { await Task.yield() }
        XCTAssertEqual(life.running, ["r1"])
        life.cancel("r1")
        XCTAssertTrue(life.running.isEmpty, "the signal goes at once")
        let outcome = await run.value
        XCTAssertEqual(outcome, .cancelled)
        XCTAssertTrue(life.running.isEmpty)
        XCTAssertTrue(life.failed.isEmpty)
    }

    func testEarlyPCResultLeavesNoSignalAndNoFailure() async {
        let life = PreviewLifecycle()
        let outcome = await life.run(recording: "r1") { analysis in
            await analysis(true)
            await analysis(false)
            return ["text"]
        } save: { _ in false }
        XCTAssertEqual(outcome, .notNeeded)
        XCTAssertTrue(life.running.isEmpty)
        XCTAssertTrue(life.failed.isEmpty)
    }

    func testNewRunClearsEarlierFailure() async {
        let life = PreviewLifecycle()
        _ = await life.run(recording: "r1") { (_) -> [String] in throw Boom() } save: { _ in true }
        XCTAssertEqual(life.failed, ["r1"])
        let outcome = await life.run(recording: "r1") { _ in ["x"] } save: { _ in true }
        XCTAssertEqual(outcome, .saved)
        XCTAssertTrue(life.failed.isEmpty)
    }
}

final class ForegroundUploadsTests: XCTestCase {
    func testRunningUploadShowsAsUploadingBeforeTheCoreReloads() {
        var up = ForegroundUploads()
        XCTAssertEqual(up.shownStage(of: 7, .recorded), .recorded)
        up.begin(7)
        XCTAssertEqual(up.shownStage(of: 7, .recorded), .uploading)
        XCTAssertEqual(up.shownStage(of: 8, .recorded), .recorded)
        // the cloud pulses and no percentage is invented
        let s = RecordingStages(journal: .stopped, hasRecording: true, previewRunning: false, previewFinished: false,
                                tracks: [.init(trackID: "a", attemptID: 7, stage: up.shownStage(of: 7, .recorded), size: 100)])
        XCTAssertEqual(s.cloud, .active)
        XCTAssertNil(s.uploadProgress)
    }

    func testEndErrorAndCancelClearTheRun() {
        var up = ForegroundUploads()
        up.begin(1)
        up.end(1)
        XCTAssertFalse(up.isRunning(1))
        // the core has already moved a failed or cancelled item on
        up.begin(2)
        up.begin(3)
        up.keepOnly(waiting: [(2, .failed), (3, .uploading)])
        XCTAssertFalse(up.isRunning(2))
        XCTAssertTrue(up.isRunning(3))
        XCTAssertEqual(up.shownStage(of: 2, .failed), .failed)
        up.keepOnly(waiting: [(3, .waiting)])
        XCTAssertTrue(up.ids.isEmpty)
    }

    func testLaterStagesAreNotPulledBack() {
        var up = ForegroundUploads()
        up.begin(5)
        XCTAssertEqual(up.shownStage(of: 5, .waiting), .waiting)
        XCTAssertEqual(up.shownStage(of: 5, .transcribed), .transcribed)
    }
}

final class LastResultTests: XCTestCase {
    private func temp() -> URL {
        FileManager.default.temporaryDirectory.appendingPathComponent("nv-last-\(UUID().uuidString).json")
    }

    func testRestoresOnlyWhileTheRecordingIsValid() throws {
        let url = temp()
        defer { LastResult.clear(at: url) }
        let r = LastResult(journal: UUID(), kind: .memo, recordedMs: 4200, recording: "rec-1")
        try r.save(to: url)
        XCTAssertEqual(LastResult.restore(from: url) { $0 == "rec-1" }, r)
        // trashed, purged or removed by a sync tombstone: gone for good
        XCTAssertNil(LastResult.restore(from: url) { _ in false })
        XCTAssertNil(LastResult.load(from: url))
    }

    func testClearAndMissingFile() throws {
        let url = temp()
        XCTAssertNil(LastResult.load(from: url))
        try LastResult(journal: UUID(), kind: .note, recordedMs: 1, recording: "x").save(to: url)
        LastResult.clear(at: url)
        XCTAssertNil(LastResult.load(from: url))
    }
}
