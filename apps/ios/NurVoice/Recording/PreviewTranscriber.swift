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
    static func transcribe(pieces: [(url: URL, offsetMs: Int64)], language: String) async throws -> [TimedLine] {
        guard let locale = await SpeechTranscriber.supportedLocale(equivalentTo: Locale(identifier: language)) else {
            throw Failure.languageUnsupported(language)
        }
        var all: [TimedWord] = []
        for piece in pieces {
            let shift = UInt64(max(0, piece.offsetMs))
            for w in try await words(in: piece.url, locale: locale) {
                all.append(TimedWord(startMs: w.startMs + shift, endMs: w.endMs + shift, text: w.text))
            }
        }
        return SentenceBuilder.lines(from: all)
    }

    private static func words(in url: URL, locale: Locale) async throws -> [TimedWord] {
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

        if let last = try await analyzer.analyzeSequence(from: file) {
            try await analyzer.finalizeAndFinish(through: last)
        } else {
            await analyzer.cancelAndFinishNow()
        }
        return try await collector.value
    }

    private static func ms(_ t: CMTime) -> UInt64 {
        let s = t.seconds
        return s.isFinite && s > 0 ? UInt64(s * 1000) : 0
    }
}
