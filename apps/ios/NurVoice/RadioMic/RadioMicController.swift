import AVFoundation
import Foundation
import NurVoiceKit
import Observation
import UIKit

/// The phone as a radio microphone for the PC: tap, speak, tap again; the
/// node transcribes it at once and puts the text on the PC's clipboard.
/// Nothing is archived or queued, and nothing stays on the phone except
/// the last text (to copy here as well).
@MainActor
@Observable
final class RadioMicController: RadioMicCommandHandler {
    enum Phase: Equatable {
        case idle
        case connecting
        case streaming(since: Date)
        case sending
        case done(text: String)
        case failed(String)
    }

    private(set) var phase: Phase = .idle
    var toClipboard = true

    @ObservationIgnored private let box: CoreBox
    @ObservationIgnored private var stream: RadioMicStream?
    @ObservationIgnored private let activity = LiveActivityController()
    /// Finds a route when there is none yet (the app model's connect).
    @ObservationIgnored var connect: () async -> Void = {}
    @ObservationIgnored var language: () -> String? = { nil }
    /// The recorder must not run at the same time (one audio session).
    @ObservationIgnored var recorderBusy: () -> Bool = { false }

    init(box: CoreBox) {
        self.box = box
    }

    var isStreaming: Bool {
        if case .streaming = phase { return true }
        return phase == .connecting
    }

    var level: Float { stream?.level ?? 0 }

    // MARK: - RadioMicCommandHandler

    func startRadioMic(origin: String) async throws {
        try await start()
    }

    func stopRadioMic() async throws {
        await stop()
    }

    // MARK: -

    func start() async throws {
        guard !isStreaming, phase != .sending else { return }
        guard !recorderBusy() else { throw RadioMicError.recorderRunning }
        guard let core = box.core else { throw MobileError.NotPaired }
        phase = .connecting
        var started: RadioMicStream?
        var sessionActive = false
        do {
            var plan = try core.liveDictation()
            if plan == nil {
                await connect()
                plan = try core.liveDictation()
            }
            guard let plan else { throw RadioMicError.noRoute }
            guard await AVAudioApplication.requestRecordPermission() else {
                throw RecordingController.RecorderError.microphoneDenied
            }
            let s = AVAudioSession.sharedInstance()
            try s.setCategory(.record, mode: .default, options: [])
            try? s.setAllowHapticsAndSystemSoundsDuringRecording(true)
            try s.setActive(true)
            sessionActive = true
            let st = RadioMicStream(request: plan)
            started = st
            st.onEarlyEnd = { error in
                Task { @MainActor [weak self] in self?.brokeOff(error) }
            }
            try st.start(language: language(), toClipboard: toClipboard)
            stream = st
            let now = Date()
            phase = .streaming(since: now)
            activity.start(journal: UUID(), kind: RecordingActivityAttributes.radioKind, since: now)
            activity.update(.init(state: "streaming", since: now))
        } catch {
            // the stream that failed to start is not `stream` yet: its tap,
            // engine and upload task go here, and the session only if this
            // start took it (the recorder may hold it)
            started?.onEarlyEnd = nil
            started?.cancel()
            stream = nil
            if sessionActive {
                try? AVAudioSession.sharedInstance().setActive(false, options: .notifyOthersOnDeactivation)
            }
            phase = .failed(userMessage(error))
            throw error
        }
    }

    func stop() async {
        guard case .streaming = phase, let st = stream else { return }
        phase = .sending
        activity.update(.init(state: "running"))
        defer {
            stream = nil
            try? AVAudioSession.sharedInstance().setActive(false, options: .notifyOthersOnDeactivation)
        }
        do {
            let answer = try await st.finish()
            guard (200..<300).contains(answer.status) else {
                let msg = APIErrorBody.parse(answer.body)?.message ?? "HTTP \(answer.status)"
                phase = .failed(answer.status == 401 ? BlockKey.tokenInvalid.hint : String(localized: "The PC refused: \(msg)"))
                activity.end(state: .init(state: "failed"))
                return
            }
            let text = (try? JSONDecoder().decode(TextAnswer.self, from: answer.body).text) ?? ""
            phase = .done(text: text.trimmingCharacters(in: .whitespacesAndNewlines))
            activity.end(state: nil)
        } catch {
            phase = .failed(userMessage(error))
            activity.end(state: .init(state: "failed"))
        }
    }

    func cancel() {
        stream?.cancel()
        stream = nil
        try? AVAudioSession.sharedInstance().setActive(false, options: .notifyOthersOnDeactivation)
        activity.end(state: nil)
        phase = .idle
    }

    func copyHere() {
        if case .done(let text) = phase, !text.isEmpty {
            Zwischenablage.kopiere(text)
        }
    }

    private func brokeOff(_ error: Error?) {
        guard case .streaming = phase else { return }
        stream?.cancel()
        stream = nil
        try? AVAudioSession.sharedInstance().setActive(false, options: .notifyOthersOnDeactivation)
        activity.end(state: .init(state: "failed"))
        phase = .failed(error.map(userMessage) ?? String(localized: "The PC ended the connection."))
    }

    private struct TextAnswer: Decodable {
        var text: String
    }
}
