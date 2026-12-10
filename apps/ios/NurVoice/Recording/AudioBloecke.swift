import AVFoundation
import Foundation
import NurVoiceKit

/// Reads an audio file block by block and tells how loud each block is. The
/// one reader behind the player's waveform (`PlayerModel.wellenform`) and the
/// recorder's level track (`PegelRechner`).
enum AudioBloecke {
    /// Calls `block` once per `chunk` frames with the block's start in
    /// milliseconds from the start of the file, its RMS (every fourth
    /// sample, which is enough for a picture) and, with `spitze`, its peak
    /// (every sample). A file that cannot be opened is silence; a file that
    /// breaks off (one still being written) ends where it breaks.
    nonisolated static func lies(pfad: String, chunk: AVAudioFrameCount = 4096, spitze: Bool = false,
                                 _ block: (_ ms: Double, _ rms: Float, _ peak: Float) -> Void) {
        guard let f = try? AVAudioFile(forReading: URL(fileURLWithPath: pfad)),
              let buf = AVAudioPCMBuffer(pcmFormat: f.processingFormat, frameCapacity: chunk) else { return }
        let rate = f.processingFormat.sampleRate
        var frame: AVAudioFramePosition = 0
        while (try? f.read(into: buf, frameCount: chunk)) != nil, buf.frameLength > 0 {
            guard let ch = buf.floatChannelData?[0] else { break }
            let n = Int(buf.frameLength)
            var summe: Float = 0
            var i = 0
            while i < n {
                summe += ch[i] * ch[i]
                i += 4
            }
            let rms = (summe / Float(max(1, n / 4))).squareRoot()
            var peak: Float = 0
            if spitze {
                for k in 0..<n { peak = max(peak, abs(ch[k])) }
            }
            block(Double(frame) / rate * 1000, rms, peak)
            frame += AVAudioFramePosition(n)
        }
    }
}

/// The level track of a recording, rebuilt from its segment files: what the
/// live collection missed while the app was suspended. Peak levels in bins of
/// 100 ms like the live ones (the capture meters the peak of each buffer), the
/// last two minutes of recorded time. Which files, and where on the time line,
/// is `LevelTrace.sources`.
enum PegelRechner {
    /// nil when no file could be read: the bins would be silence only for lack of audio.
    nonisolated static func spur(journal: RecordingJournal, folder: URL, recordedMs: UInt64) -> [Float]? {
        var bins = LevelBins(endMs: recordedMs)
        for quelle in LevelTrace.sources(journal: journal, recordedMs: recordedMs) {
            let von = quelle.offsetMs
            AudioBloecke.lies(pfad: folder.appendingPathComponent(quelle.file).path, chunk: 1024, spitze: true) { ms, _, peak in
                bins.add(peak: peak, atMs: von + ms)
            }
        }
        return bins.heard ? bins.levels : nil
    }
}

/// Writes the last level track to disk in the order it was asked for: one
/// serial queue, so an older save can never overwrite a newer one or a removal.
final class SpurSchreiber: Sendable {
    let url: URL
    private let queue = DispatchQueue(label: "org.nurvoice.spur", qos: .utility)

    init(url: URL) {
        self.url = url
    }

    func sichere(_ trace: LevelTrace) {
        let url = url
        queue.async { try? trace.save(to: url) }
    }

    func loesche() {
        let url = url
        queue.async { LevelTrace.clear(at: url) }
    }
}
