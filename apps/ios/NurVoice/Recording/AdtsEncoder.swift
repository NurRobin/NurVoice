import AVFoundation
import Foundation
import NurVoiceKit

/// PCM in, AAC frames with ADTS headers out. One encoder runs through a
/// whole piece, so its segment files are one continuous stream cut at
/// frame boundaries: joined again they play without the encoder delay
/// that a new encoder per file would put at every cut.
final class AdtsEncoder {
    let converter: AVAudioConverter
    let output: AVAudioFormat
    private let rateIndex: Int
    private let channels: Int

    /// AAC's encoder delay in frames: the silence at the start of a piece,
    /// left out again by the edit list of the joined `.m4a`.
    static let primingFrames: UInt32 = 2112

    enum Failure: LocalizedError {
        case unsupportedFormat(Double, UInt32)

        var errorDescription: String? {
            switch self {
            case .unsupportedFormat(let r, let c): String(localized: "Microphone format not supported (\(Int(r)) Hz, \(c) channels).")
            }
        }
    }

    init(input: AVAudioFormat) throws {
        let ch = min(input.channelCount, 2)
        guard let index = ADTS.rateIndex(for: Int(input.sampleRate)) else {
            throw Failure.unsupportedFormat(input.sampleRate, input.channelCount)
        }
        var desc = AudioStreamBasicDescription(
            mSampleRate: input.sampleRate, mFormatID: kAudioFormatMPEG4AAC, mFormatFlags: 0,
            mBytesPerPacket: 0, mFramesPerPacket: 1024, mBytesPerFrame: 0, mChannelsPerFrame: ch,
            mBitsPerChannel: 0, mReserved: 0)
        guard let out = AVAudioFormat(streamDescription: &desc),
              let conv = AVAudioConverter(from: input, to: out) else {
            throw Failure.unsupportedFormat(input.sampleRate, input.channelCount)
        }
        conv.bitRate = 64_000 * Int(ch)
        converter = conv
        output = out
        rateIndex = index
        channels = Int(ch)
    }

    /// Encodes `buffer` (nil with `flush` at the end of the piece) and
    /// answers the finished frames, each with its ADTS header. The encoder
    /// keeps what does not fill a frame yet for the next call.
    func encode(_ buffer: AVAudioPCMBuffer?, flush: Bool = false) throws -> Data {
        var out = Data()
        let feed = Feed(buffer: buffer, flush: flush)
        while true {
            let cb = AVAudioCompressedBuffer(format: output, packetCapacity: 16,
                                             maximumPacketSize: max(converter.maximumOutputPacketSize, 1536))
            var error: NSError?
            let status = converter.convert(to: cb, error: &error) { _, inStatus in
                if let b = feed.take() {
                    inStatus.pointee = .haveData
                    return b
                }
                inStatus.pointee = feed.flush ? .endOfStream : .noDataNow
                return nil
            }
            if let error { throw error }
            append(cb, to: &out)
            // a full output buffer means more frames may be waiting
            guard status == .haveData, cb.packetCount == cb.packetCapacity else { break }
        }
        return out
    }

    private func append(_ cb: AVAudioCompressedBuffer, to out: inout Data) {
        guard let descs = cb.packetDescriptions else { return }
        let base = cb.data.assumingMemoryBound(to: UInt8.self)
        for i in 0..<Int(cb.packetCount) {
            let d = descs[i]
            let size = Int(d.mDataByteSize)
            guard size > 0 else { continue }
            out.append(contentsOf: ADTS.header(payload: size, rateIndex: rateIndex, channels: channels))
            out.append(base + Int(d.mStartOffset), count: size)
        }
    }

    /// The one input buffer of a call, handed to the converter once.
    private final class Feed: @unchecked Sendable {
        private var buffer: AVAudioPCMBuffer?
        let flush: Bool

        init(buffer: AVAudioPCMBuffer?, flush: Bool) {
            self.buffer = buffer
            self.flush = flush
        }

        func take() -> AVAudioPCMBuffer? {
            defer { buffer = nil }
            return buffer
        }
    }
}
