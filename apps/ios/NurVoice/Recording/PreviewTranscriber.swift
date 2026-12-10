import AVFoundation
import Foundation
import NurVoiceKit
import Speech

/// The on-device preview transcript with Apple's SpeechAnalyzer (iOS 26).
/// It is stored as its own transcript version with model `ios-speech`;
/// the PC's transcript replaces it in the view once it arrives.
enum PreviewTranscriber {
    enum Failure: LocalizedError {
        case languageUnsupported(String)

        var errorDescription: String? {
            switch self {
            case .languageUnsupported(let l): String(localized: "Preview transcript: language \(l) is not supported on this device.")
            }
        }
    }

    /// Transcribes the pieces of a recording, each shifted by its offset,
    /// and joins the words into sentence lines.
    static func transcribe(pieces: [(url: URL, offsetMs: Int64)], language: String,
                           analysisChanged: @escaping @MainActor @Sendable (Bool) -> Void) async throws -> [TimedLine] {
        guard let locale = await SpeechTranscriber.supportedLocale(equivalentTo: Locale(identifier: language)) else {
            throw Failure.languageUnsupported(language)
        }
        var all: [TimedWord] = []
        for piece in pieces {
            let shift = UInt64(max(0, piece.offsetMs))
            for w in try await words(in: piece.url, locale: locale, analysisChanged: analysisChanged) {
                all.append(TimedWord(startMs: w.startMs + shift, endMs: w.endMs + shift, text: w.text))
            }
        }
        return SentenceBuilder.lines(from: all)
    }

    private static func words(in url: URL, locale: Locale,
                              analysisChanged: @escaping @MainActor @Sendable (Bool) -> Void) async throws -> [TimedWord] {
        let transcriber = SpeechTranscriber(
            locale: locale,
            transcriptionOptions: [],
            reportingOptions: [],
            attributeOptions: [.audioTimeRange]
        )
        // The language model is a system asset; the first use downloads it.
        if let request = try await AssetInventory.assetInstallationRequest(supporting: [transcriber]) {
            try await request.downloadAndInstall()
        }
        let analyzer = SpeechAnalyzer(modules: [transcriber])
        let file = try AVAudioFile(forReading: url)

        let collector = Task { () -> [TimedWord] in
            var out: [TimedWord] = []
            for try await result in transcriber.results {
                let text = result.text
                for run in text.runs {
                    guard let range = run.audioTimeRange else { continue }
                    let piece = String(text[run.range].characters)
                    guard !piece.trimmingCharacters(in: .whitespaces).isEmpty else { continue }
                    out.append(TimedWord(
                        startMs: ms(range.start),
                        endMs: ms(range.end),
                        text: piece
                    ))
                }
            }
            return out
        }

        // From here on the analyzer really computes: the phone icon is lit
        // only between the two `analysisChanged` calls, never while the
        // asset above was prepared or downloaded. Cancelling stops the
        // analyzer and the collector together.
        do {
            try Task.checkCancellation()
            await analysisChanged(true)
            let result = try await withTaskCancellationHandler {
                if let last = try await analyzer.analyzeSequence(from: file) {
                    try await analyzer.finalizeAndFinish(through: last)
                } else {
                    await analyzer.cancelAndFinishNow()
                }
                return try await collector.value
            } onCancel: {
                collector.cancel()
                Task { await analyzer.cancelAndFinishNow() }
            }
            await analysisChanged(false)
            return result
        } catch {
            await analysisChanged(false)
            collector.cancel()
            await analyzer.cancelAndFinishNow()
            throw error
        }
    }

    private static func ms(_ t: CMTime) -> UInt64 {
        let s = t.seconds
        return s.isFinite && s > 0 ? UInt64(s * 1000) : 0
    }
}
