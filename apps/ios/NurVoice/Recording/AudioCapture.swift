import AVFoundation
import Foundation
import NurVoiceKit

/// Microphone to AAC segment files. The input tap hands buffers to a
/// serial queue that writes them; every `SegmentPolicy.segmentMs` the
/// current file is closed and the next one opened. Segments are ADTS
/// (`.aac`) from one encoder per piece: every frame carries its own header
/// and goes to the file as soon as it is encoded, so after a crash the open
/// segment is readable up to its last complete frame (see `ADTS.trim`).
/// The pieces handed to the core are joined into `.m4a` without
/// re-encoding (`PieceAssembler`).
final class AudioCapture: @unchecked Sendable {
    /// Replaced after a media services reset, which leaves the old one dead.
    private var engine = AVAudioEngine()
    private var configObserver: NSObjectProtocol?
    /// The engine stopped itself because its input changed (headset or
    /// CarPlay connected, another app took the session): called on any
    /// thread, the owner restarts the capture as a new piece.
    var onConfigurationChange: (@Sendable () -> Void)?
    /// A segment could not be opened or written (disk full, file gone):
    /// called once, on the capture queue, with the piece, the time and the
    /// error text. Nothing more is written until the next `start`.
    var onWriteFailure: (@Sendable (Int, UInt64, String) -> Void)?
    private let queue = DispatchQueue(label: "nurvoice.capture", qos: .userInitiated)
    private var file: FileHandle?
    private var encoder: AdtsEncoder?
    private var segmentStartedMs: UInt64 = 0
    private var folder: URL?
    private var policy = SegmentPolicy()
    private var piece = 0
    private var segment = 0
    /// Told about every rotation (closed at, next file) so the owner can
    /// update its journal. The name follows `RecordingJournal.segmentFile`,
    /// so the writer never waits for the main actor.
    private var onRotate: (@Sendable (UInt64, String) -> Void)?
    /// Input level 0...1 for the meter, updated on the capture queue.
    private let levelLock = NSLock()
    private var _level: Float = 0

    var level: Float {
        levelLock.lock()
        defer { levelLock.unlock() }
        return _level
    }

    /// Extension of the segment files: AAC in ADTS frames.
    static let fileExtension = "aac"
    /// Extension and type of a piece once its segments are joined.
    static let assembledExtension = "m4a"
    static let mime = "audio/mp4"

    /// Starts writing piece `piece` into `folder`, beginning with its first
    /// segment file. The audio session must already be active (see
    /// RecordingController).
    func start(folder: URL, piece: Int, firstFile: String, policy: SegmentPolicy,
               onRotate: @escaping @Sendable (UInt64, String) -> Void) throws {
        let input = engine.inputNode
        let format = input.outputFormat(forBus: 0)
        guard format.sampleRate > 0, format.channelCount > 0 else {
            throw CaptureError.noInput
        }
        try queue.sync {
            self.folder = folder
            self.policy = policy
            self.piece = piece
            self.segment = 0
            self.onRotate = onRotate
            self.encoder = try AdtsEncoder(input: format)
            try self.open(file: firstFile, at: nowMs())
        }
        // a tap left from an earlier failed start would make installTap trap
        input.removeTap(onBus: 0)
        input.installTap(onBus: 0, bufferSize: 4096, format: format) { [weak self] buffer, _ in
            guard let self else { return }
            // The tap's buffer is reused by the engine: copy before hopping queues.
            guard let copy = Self.copy(buffer) else { return }
            let item = Handoff(buffer: copy, format: format)
            self.queue.async { self.write(item.buffer, format: item.format) }
        }
        configObserver = NotificationCenter.default.addObserver(
            forName: .AVAudioEngineConfigurationChange, object: engine, queue: nil
        ) { [weak self] _ in self?.onConfigurationChange?() }
        engine.prepare()
        do {
            try engine.start()
        } catch {
            // nothing was recorded: leave no tap, observer or empty file behind
            stop()
            try? FileManager.default.removeItem(at: folder.appendingPathComponent(firstFile))
            throw error
        }
    }

    /// Stops the engine and closes the open segment.
    func stop() {
        if let o = configObserver {
            NotificationCenter.default.removeObserver(o)
            configObserver = nil
        }
        engine.inputNode.removeTap(onBus: 0)
        engine.stop()
        queue.sync {
            // the frames the encoder still holds end the piece
            if let file = self.file, let rest = try? self.encoder?.encode(nil, flush: true), !rest.isEmpty {
                try? file.write(contentsOf: rest)
            }
            try? self.file?.close()
            self.file = nil
            self.encoder = nil
            self.onRotate = nil
        }
    }

    var isRunning: Bool { engine.isRunning }

    /// A new engine after the media services were reset; the next `start`
    /// uses it.
    func reset() {
        stop()
        engine = AVAudioEngine()
    }

    private func write(_ buffer: AVAudioPCMBuffer, format: AVAudioFormat) {
        let now = nowMs()
        if file != nil, policy.shouldRotate(segmentStartedMs: segmentStartedMs, now: now) {
            segment += 1
            let next = RecordingJournal.segmentFile(piece: piece, segment: segment, ext: Self.fileExtension)
            try? file?.close()
            file = nil
            do {
                try open(file: next, at: now)
            } catch {
                failed(at: now, error)
                return
            }
            onRotate?(now, next)
        }
        guard let file, let encoder else { return }
        do {
            let frames = try encoder.encode(buffer)
            if !frames.isEmpty { try file.write(contentsOf: frames) }
        } catch {
            // the segment so far stays readable; the owner ends the piece
            // and tells the user
            try? file.close()
            self.file = nil
            failed(at: now, error)
            return
        }
        updateLevel(buffer)
    }

    private func failed(at ms: UInt64, _ error: Error) {
        onRotate = nil
        onWriteFailure?(piece, ms, error.localizedDescription)
    }

    private func open(file name: String, at ms: UInt64) throws {
        guard let folder else { return }
        let url = folder.appendingPathComponent(name)
        // The folder's protection class (until first unlock) lets the next
        // segment open and the handover read it while the phone is locked.
        guard FileManager.default.createFile(atPath: url.path, contents: nil) else {
            throw CocoaError(.fileWriteUnknown, userInfo: [NSFilePathErrorKey: url.path])
        }
        file = try FileHandle(forWritingTo: url)
        segmentStartedMs = ms
    }

    private func updateLevel(_ buffer: AVAudioPCMBuffer) {
        guard let ch = buffer.floatChannelData?[0] else { return }
        let n = Int(buffer.frameLength)
        guard n > 0 else { return }
        var peak: Float = 0
        for i in 0..<n { peak = max(peak, abs(ch[i])) }
        levelLock.lock()
        _level = peak
        levelLock.unlock()
    }

    private static func copy(_ b: AVAudioPCMBuffer) -> AVAudioPCMBuffer? {
        guard let c = AVAudioPCMBuffer(pcmFormat: b.format, frameCapacity: b.frameLength) else { return nil }
        c.frameLength = b.frameLength
        let channels = Int(b.format.channelCount)
        if let src = b.floatChannelData, let dst = c.floatChannelData {
            for ch in 0..<channels {
                dst[ch].update(from: src[ch], count: Int(b.frameLength))
            }
        } else if let src = b.int16ChannelData, let dst = c.int16ChannelData {
            for ch in 0..<channels {
                dst[ch].update(from: src[ch], count: Int(b.frameLength))
            }
        } else {
            return nil
        }
        return c
    }

    /// A copied buffer handed from the audio thread to the writer queue;
    /// nothing else touches it afterwards.
    private struct Handoff: @unchecked Sendable {
        let buffer: AVAudioPCMBuffer
        let format: AVAudioFormat
    }

    enum CaptureError: LocalizedError {
        case noInput
        var errorDescription: String? { String(localized: "No microphone available.") }
    }
}
