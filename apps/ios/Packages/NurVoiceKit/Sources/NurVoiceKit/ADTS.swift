import Foundation

/// AAC in ADTS framing: every frame carries its own 7-byte header with its
/// length, so a file cut off by a crash is readable up to its last
/// complete frame. The recorder writes its segments this way and trims an
/// open segment after a crash.
public enum ADTS {
    /// Sampling rates by the header's 4-bit index.
    static let rates: [Int] = [96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350]

    /// The header's index of a sampling rate, nil for one ADTS cannot carry.
    public static func rateIndex(for rate: Int) -> Int? {
        rates.firstIndex(of: rate)
    }

    /// The run of complete frames at the start of `bytes`.
    public struct Prefix: Equatable, Sendable {
        /// Bytes covered by complete frames.
        public var bytes: Int
        public var frames: Int
        /// Audio in those frames (1024 samples per raw data block).
        public var durationMs: UInt64
    }

    /// Walks the frames from the start and stops at the first one that is
    /// cut off or not a frame at all.
    public static func completePrefix(_ data: Data) -> Prefix {
        var p = Prefix(bytes: 0, frames: 0, durationMs: 0)
        var samples: [Int: Int] = [:]
        data.withUnsafeBytes { (raw: UnsafeRawBufferPointer) in
            let b = raw.bindMemory(to: UInt8.self)
            let n = b.count
            var i = 0
            while i + 7 <= n {
                // 12-bit sync word, layer 00
                guard b[i] == 0xFF, b[i + 1] & 0xF6 == 0xF0 else { break }
                let length = Int(b[i + 3] & 0x03) << 11 | Int(b[i + 4]) << 3 | Int(b[i + 5]) >> 5
                let protectionAbsent = b[i + 1] & 0x01 == 1
                guard length >= (protectionAbsent ? 7 : 9), i + length <= n else { break }
                let rateIndex = Int(b[i + 2] >> 2) & 0x0F
                guard rateIndex < rates.count else { break }
                let blocks = Int(b[i + 6] & 0x03) + 1
                samples[rates[rateIndex], default: 0] += 1024 * blocks
                p.frames += 1
                i += length
                p.bytes = i
            }
        }
        p.durationMs = samples.reduce(0) { $0 + UInt64($1.value) * 1000 / UInt64($1.key) }
        return p
    }

    /// Cuts the file at `url` back to its complete frames and answers what
    /// is left. A file without a single complete frame is left as it is
    /// (frames 0); the caller drops it.
    @discardableResult
    public static func trim(fileAt url: URL) throws -> Prefix {
        let data = try Data(contentsOf: url)
        let p = completePrefix(data)
        if p.frames > 0, p.bytes < data.count {
            let h = try FileHandle(forWritingTo: url)
            defer { try? h.close() }
            try h.truncate(atOffset: UInt64(p.bytes))
            try h.synchronize()
        }
        return p
    }

    /// One frame header for `payload` bytes (tests and tools): AAC LC,
    /// no CRC, one raw data block.
    public static func header(payload: Int, rateIndex: Int = 3, channels: Int = 1) -> [UInt8] {
        let length = payload + 7
        return [
            0xFF, 0xF1,
            UInt8(1 << 6 | (rateIndex & 0x0F) << 2 | (channels >> 2) & 0x01),
            UInt8((channels & 0x03) << 6 | (length >> 11) & 0x03),
            UInt8((length >> 3) & 0xFF),
            UInt8((length & 0x07) << 5 | 0x1F),
            0xFC,
        ]
    }
}
