import XCTest
@testable import NurVoiceKit

final class RecordingStagesTests: XCTestCase {
    func testUncertainClockOmitsOnlyTransitTimes() {
        let history = RecordingStages.History(#"""
        [{"at_ms":100,"reason":"uploaded"},
         {"at_ms":200,"reason":"transcribing","pc_clock_reliable":false},
         {"at_ms":700,"reason":"done","pc_clock_reliable":false},
         {"at_ms":800,"reason":"delivered"}]
        """#)
        XCTAssertNil(history.durationMs(at: 0))
        XCTAssertEqual(history.durationMs(at: 1), 500)
        XCTAssertNil(history.durationMs(at: 2))
    }

    func testTimelineTimesParallelStagesSeparatelyAndStripsContent() {
        let history = RecordingStages.History(#"""
        [{"at_ms":100,"reason":"preview","name":"private"},
         {"at_ms":150,"reason":"upload","transfer":{"network":"wifi","route":"lan","expensive":false,"constrained":true,"ssid":"private"}},
         {"at_ms":180,"reason":"preview_done","text":"private"},
         {"at_ms":250,"reason":"uploaded","audio":[42]},
         {"at_ms":260,"reason":"waiting_gpu","gpu_pct":72,"window_s":30}]
        """#)
        XCTAssertEqual(history.durationMs(at: 0), 80)
        XCTAssertEqual(history.durationMs(at: 1), 100)
        XCTAssertNil(history.durationMs(at: 4))
        XCTAssertTrue(history.feedback.contains("LAN"))
        XCTAssertTrue(history.feedback.contains("72 %"))
        XCTAssertFalse(history.feedback.contains("private"))
        XCTAssertFalse(history.feedback.contains("42"))
        XCTAssertEqual(RecordingStages.History(nil).feedback, "")
    }

    func testRecordingAndPreviewCanOverlapUpload() {
        let s = RecordingStages(journal: .stopped, hasRecording: true, previewRunning: true,
                                previewFinished: false, tracks: [.init(stage: .uploading, size: 100, sent: 40)])
        XCTAssertEqual(s.microphone, .done)
        XCTAssertEqual(s.phone, .active)
        XCTAssertEqual(s.cloud, .progress(0.4))
        XCTAssertEqual(s.uploadProgress, 0.4)
        XCTAssertEqual(s.pc, .off)
    }

    func testUnknownProgressDoesNotInventPercentage() {
        let s = RecordingStages(journal: .stopped, hasRecording: true, previewRunning: false,
                                previewFinished: false, tracks: [.init(stage: .uploading, size: 100)])
        XCTAssertEqual(s.cloud, .active)
        XCTAssertNil(s.uploadProgress)
    }

    func testUploadWithoutBytesIsIndeterminate() {
        let s = RecordingStages(journal: .stopped, hasRecording: true, previewRunning: false,
                                previewFinished: true, tracks: [.init(stage: .uploading, size: 100)])
        XCTAssertTrue(s.uploadIndeterminate)
        XCTAssertEqual(s.cloud, .active)
        XCTAssertNil(s.uploadProgress)
    }

    func testUploadWithPercentageIsNotIndeterminate() {
        let s = RecordingStages(journal: .stopped, hasRecording: true, previewRunning: false,
                                previewFinished: true, tracks: [.init(stage: .uploading, size: 100, sent: 40)])
        XCTAssertFalse(s.uploadIndeterminate)
        XCTAssertEqual(s.uploadProgress, 0.4)
    }

    func testMailboxDeliveryIsNotAnUpload() {
        let s = RecordingStages(journal: .stopped, hasRecording: true, previewRunning: false,
                                previewFinished: true,
                                tracks: [.init(stage: .waiting, size: 100, mailboxDelivered: true)])
        XCTAssertEqual(s.cloud, .active)
        XCTAssertFalse(s.uploadIndeterminate)
        XCTAssertNil(s.uploadProgress)
    }

    func testFailedUploadIsNotIndeterminate() {
        let s = RecordingStages(journal: .stopped, hasRecording: true, previewRunning: false,
                                previewFinished: true, tracks: [.init(stage: .failed, size: 100)])
        XCTAssertEqual(s.cloud, .error)
        XCTAssertFalse(s.uploadIndeterminate)
    }

    func testDoneAndIdleAreNotIndeterminate() {
        let idle = RecordingStages(journal: .recording, hasRecording: true, previewRunning: false,
                                   previewFinished: false, tracks: [])
        XCTAssertFalse(idle.uploadIndeterminate)
        let done = RecordingStages(journal: .stopped, hasRecording: true, previewRunning: false,
                                   previewFinished: true,
                                   tracks: [.init(stage: .transcribed, size: 100, pcConfirmed: true)])
        XCTAssertFalse(done.uploadIndeterminate)
    }

    func testMailboxIsNotPC() {
        let s = RecordingStages(journal: .stopped, hasRecording: true, previewRunning: false,
                                previewFinished: true,
                                tracks: [.init(stage: .waiting, size: 100, mailboxDelivered: true)])
        XCTAssertEqual(s.cloud, .active)
        XCTAssertEqual(s.pc, .off)
    }

    func testProgressIncludesEveryTrack() {
        let s = RecordingStages(journal: .stopped, hasRecording: true, previewRunning: false,
                                previewFinished: true, tracks: [
                                    .init(stage: .transcribing, size: 100, pcConfirmed: true),
                                    .init(stage: .uploading, size: 300, sent: 60)
                                ])
        XCTAssertEqual(s.uploadProgress, 0.4)
        XCTAssertEqual(s.pc, .active)
    }

    func testMissingTrackPreventsFalseCompletionAndPercentage() {
        let s = RecordingStages(journal: .stopped, hasRecording: true, previewRunning: false,
                                previewFinished: false, tracks: [.init(trackID: "a", stage: .uploading, size: 100, sent: 40)],
                                expectedTracks: ["a", "b"])
        XCTAssertEqual(s.cloud, .active)
        XCTAssertNil(s.uploadProgress)
    }

    func testNewestAttemptWinsForEachExpectedTrack() {
        let s = RecordingStages(journal: .stopped, hasRecording: true, previewRunning: false,
                                previewFinished: false, tracks: [
                                    .init(trackID: "a", attemptID: 3, stage: .transcribed, size: 100, pcConfirmed: true),
                                    .init(trackID: "b", attemptID: 2, stage: .transcribed, size: 100, pcConfirmed: true),
                                    .init(trackID: "a", attemptID: 1, stage: .failed, size: 100)
                                ], expectedTracks: ["a", "b"])
        XCTAssertEqual(s.cloud, .done)
        XCTAssertEqual(s.pc, .done)
        XCTAssertEqual(s.phone, .done)
    }

    func testFailureDoesNotHideAnotherTrackUpload() {
        let s = RecordingStages(journal: .stopped, hasRecording: true, previewRunning: false,
                                previewFinished: false, tracks: [
                                    .init(trackID: "a", stage: .failed, size: 100),
                                    .init(trackID: "b", stage: .uploading, size: 100, sent: 40)
                                ], expectedTracks: ["a", "b"])
        XCTAssertEqual(s.cloud, .error)
        XCTAssertEqual(s.uploadProgress, 0.4)
    }

    func testMissingExpectedTrackCannotBeReplacedByAnotherID() {
        let s = RecordingStages(journal: .stopped, hasRecording: true, previewRunning: false,
                                previewFinished: false, tracks: [
                                    .init(trackID: "a", stage: .transcribed, size: 100, pcConfirmed: true),
                                    .init(trackID: "other", stage: .transcribed, size: 100, pcConfirmed: true)
                                ], expectedTracks: ["a", "b"])
        XCTAssertNotEqual(s.cloud, .done)
        XCTAssertNotEqual(s.pc, .done)
        XCTAssertNotEqual(s.phone, .done)
    }

    func testPreviewStillRunningAfterPCResult() {
        let s = RecordingStages(journal: .stopped, hasRecording: true, previewRunning: true,
                                previewFinished: false, tracks: [.init(stage: .transcribed, size: 100, pcConfirmed: true)])
        XCTAssertEqual(s.phone, .active)
        XCTAssertEqual(s.pc, .done)
    }

    func testMixedTracksShowUploadAndPCAtOnce() {
        let s = RecordingStages(journal: .stopped, hasRecording: true, previewRunning: true,
                                previewFinished: false, tracks: [
                                    .init(stage: .waiting, size: 100, pcConfirmed: true),
                                    .init(stage: .uploading, size: 100, sent: 20),
                                    .init(stage: .recorded, size: 100)
                                ])
        XCTAssertEqual(s.phone, .active)
        XCTAssertEqual(s.cloud, .progress(0.4))
        XCTAssertEqual(s.pc, .active)
    }

    func testPCFailureDoesNotBlameCloud() {
        let s = RecordingStages(journal: .stopped, hasRecording: true, previewRunning: false,
                                previewFinished: false,
                                tracks: [.init(stage: .failed, size: 100, pcConfirmed: true, failureOrigin: .nodeJob)])
        XCTAssertEqual(s.cloud, .done)
        XCTAssertEqual(s.pc, .error)
    }

    func testTransportAndUnknownFailuresRemainOnCloudAfterConfirmation() {
        for origin: RecordingFailureOrigin? in [.transport, nil] {
            let s = RecordingStages(journal: .stopped, hasRecording: true, previewRunning: false,
                                    previewFinished: false,
                                    tracks: [.init(stage: .failed, size: 100, pcConfirmed: true, failureOrigin: origin)])
            XCTAssertEqual(s.cloud, .error)
            XCTAssertEqual(s.pc, .off)
        }
    }

    func testUnconfirmedOldCompletedJobDoesNotLightPC() {
        let s = RecordingStages(journal: .stopped, hasRecording: true, previewRunning: false,
                                previewFinished: false, tracks: [.init(stage: .transcribed, size: 100)])
        XCTAssertEqual(s.pc, .off)
    }

    func testPreviewFailureMarksPhone() {
        let s = RecordingStages(journal: .stopped, hasRecording: true, previewRunning: false,
                                previewFinished: false, tracks: [.init(stage: .recorded, size: 100)],
                                previewError: true)
        XCTAssertEqual(s.phone, .error)
        XCTAssertEqual(s.cloud, .off)
    }

    func testCancelledIsNotDone() {
        let s = RecordingStages(journal: .stopped, hasRecording: true, previewRunning: false,
                                previewFinished: false, tracks: [.init(stage: .cancelled, size: 100)])
        XCTAssertEqual(s.cloud, .error)
        XCTAssertEqual(s.pc, .off)
    }

    func testDoneAndFailures() {
        let done = RecordingStages(journal: .stopped, hasRecording: true, previewRunning: false,
                                   previewFinished: false, tracks: [.init(stage: .transcribed, size: 100, pcConfirmed: true)])
        XCTAssertEqual(done.phone, .done)
        XCTAssertEqual(done.cloud, .done)
        XCTAssertEqual(done.pc, .done)
        let failed = RecordingStages(journal: .stopped, hasRecording: true, previewRunning: false,
                                     previewFinished: false, tracks: [.init(stage: .failed, size: 100)])
        XCTAssertEqual(failed.cloud, .error)
        XCTAssertEqual(failed.pc, .off)
    }
}
