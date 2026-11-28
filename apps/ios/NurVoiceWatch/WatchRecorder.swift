import AVFoundation
import Foundation
import NurVoiceKit
import Observation

/// Records on the watch: AAC, 16 kHz mono (small for the transfer, enough
/// for speech) into the app's own Documents/Outbox. The file is ADTS, so a
/// take cut off by a crash or a kill stays readable up to its last
/// complete frame, and its metadata is written at the start, so
/// ``WatchLink`` finds and sends it after the next launch. A take stays
/// there until the phone has it.
@MainActor
@Observable
final class WatchRecorder {
    private(set) var isRecording = false
    private(set) var startedAt: Date?
    private(set) var kind: RecordingKindKey = .memo
    private(set) var markers: [UInt64] = []
    private(set) var lastError: String?

    @ObservationIgnored private var recorder: AVAudioRecorder?
    @ObservationIgnored private var file: URL?
    @ObservationIgnored private var startedMs: UInt64 = 0
    @ObservationIgnored private var handover: WatchHandover?
    @ObservationIgnored let link: WatchLink

    init(link: WatchLink) {
        self.link = link
    }

    static var outbox: URL {
        let docs = FileManager.default.urls(for: .documentDirectory, in: .userDomainMask)[0]
        return docs.appendingPathComponent("Outbox", isDirectory: true)
    }

    func start(kind: RecordingKindKey) async {
        guard !isRecording else { return }
        lastError = nil
        guard await AVAudioApplication.requestRecordPermission() else {
            lastError = String(localized: "NurVoice may not use the watch's microphone.")
            return
        }
        do {
            let s = AVAudioSession.sharedInstance()
            try s.setCategory(.record, mode: .default, options: [])
            // the record key's latch, marks and stop are felt on the wrist
            try? s.setAllowHapticsAndSystemSoundsDuringRecording(true)
            try s.setActive(true)
            try FileManager.default.createDirectory(at: Self.outbox, withIntermediateDirectories: true)
            let url = Self.outbox.appendingPathComponent("\(UUID().uuidString.lowercased()).aac")
            let settings: [String: Any] = [
                AVFormatIDKey: kAudioFormatMPEG4AAC,
                AVSampleRateKey: 16_000,
                AVNumberOfChannelsKey: 1,
                AVEncoderBitRateKey: 32_000,
            ]
            let r = try AVAudioRecorder(url: url, settings: settings)
            guard r.record() else { throw WatchRecorderError.couldNotStart }
            recorder = r
            file = url
            self.kind = kind
            markers = []
            startedMs = UInt64((Date().timeIntervalSince1970 * 1000).rounded())
            startedAt = Date()
            isRecording = true
            handover = WatchHandover(kind: kind, startedMs: startedMs, durationMs: 0, mime: "audio/aac")
            link.activeTake = url.lastPathComponent
            link.writeMetadata(for: url, handover: handover!)
        } catch {
            lastError = String(localized: "Recording did not work: \(error.localizedDescription)")
            try? AVAudioSession.sharedInstance().setActive(false)
        }
    }

    /// Turns the running solo take into the other solo kind: the record
    /// key starts a snippet on touch-down and latches it as a long note on
    /// a quick release. The metadata on disk follows, so a take cut off by
    /// a crash reaches the phone as what it had become.
    func wechsleArt(_ kind: RecordingKindKey) {
        guard isRecording, self.kind != kind, self.kind != .meeting, kind != .meeting,
              let url = file, var h = handover else { return }
        self.kind = kind
        h.kind = kind
        handover = h
        link.writeMetadata(for: url, handover: h)
    }

    func marker() {
        guard isRecording, let r = recorder, let url = file, var h = handover else { return }
        markers.append(UInt64((r.currentTime * 1000).rounded()))
        h.markers = markers
        handover = h
        link.writeMetadata(for: url, handover: h)
    }

    /// Stops and hands the take to the phone (queued by WatchConnectivity
    /// when the phone is not reachable right now).
    func stop() {
        guard isRecording, let r = recorder, let url = file, var h = handover else { return }
        h.durationMs = max(1, UInt64((r.currentTime * 1000).rounded()))
        h.markers = markers
        r.stop()
        recorder = nil
        file = nil
        handover = nil
        isRecording = false
        startedAt = nil
        link.activeTake = nil
        try? AVAudioSession.sharedInstance().setActive(false, options: .notifyOthersOnDeactivation)
        link.send(file: url, handover: h)
    }
}

#if DEBUG
extension WatchRecorder {
    /// A screenshot scene's running take, without microphone.
    func showSample(kind: RecordingKindKey, seit: TimeInterval, markers: Int) {
        self.kind = kind
        startedAt = Date().addingTimeInterval(-seit)
        self.markers = (0..<UInt64(markers)).map { $0 * 20_000 + 5_000 }
        isRecording = true
    }
}
#endif

enum WatchRecorderError: LocalizedError {
    case couldNotStart

    var errorDescription: String? { String(localized: "The recorder does not start.") }
}
