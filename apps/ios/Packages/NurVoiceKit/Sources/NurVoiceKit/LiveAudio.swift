import Foundation

/// The phone as a radio microphone for the PC: the audio goes out while
/// it is spoken, as one chunked multipart request to the node's
/// `/v1/audio/transcriptions`; the node answers with the text when the
/// stream ends and (with `deliver=clipboard`) puts it on the PC's
/// clipboard like a hotkey dictation.
public enum RadioMic {
    /// 16 kHz mono 16-bit PCM: what the speech models take, 32 kB/s.
    public static let sampleRate = 16_000
    public static let mime = "audio/wav"
    public static let source = "phone-mic"
    /// Form field the PC reads to hand the text to its clipboard. Not part
    /// of protocol v1; a node without it ignores the field (unknown fields
    /// are ignored) and the text only comes back to the phone.
    public static let deliverField = "deliver"
    public static let deliverClipboard = "clipboard"

    /// Form fields before the file part. Never archived; urgent, so it
    /// runs before queued recordings of other devices.
    public static func fields(language: String?, toClipboard: Bool) -> [(String, String)] {
        var f: [(String, String)] = [
            ("response_format", "json"),
            ("archive", "false"),
            ("source", source),
            ("priority", "urgent"),
            ("kind", "memo"),
        ]
        if let language, !language.isEmpty { f.append(("language", language)) }
        if toClipboard { f.append((deliverField, deliverClipboard)) }
        return f
    }
}

/// A WAV header for a stream whose length is not known yet: RIFF and data
/// sizes are 0xFFFFFFFF, the convention for "until the end of the stream".
public enum StreamingWAV {
    public static func header(sampleRate: Int, channels: Int = 1, bitsPerSample: Int = 16) -> Data {
        var d = Data()
        func u32(_ v: UInt32) { withUnsafeBytes(of: v.littleEndian) { d.append(contentsOf: $0) } }
        func u16(_ v: UInt16) { withUnsafeBytes(of: v.littleEndian) { d.append(contentsOf: $0) } }
        let blockAlign = channels * bitsPerSample / 8
        d.append(contentsOf: Array("RIFF".utf8))
        u32(0xFFFF_FFFF)
        d.append(contentsOf: Array("WAVE".utf8))
        d.append(contentsOf: Array("fmt ".utf8))
        u32(16)
        u16(1) // PCM
        u16(UInt16(channels))
        u32(UInt32(sampleRate))
        u32(UInt32(sampleRate * blockAlign))
        u16(UInt16(blockAlign))
        u16(UInt16(bitsPerSample))
        d.append(contentsOf: Array("data".utf8))
        u32(0xFFFF_FFFF)
        return d
    }

    /// Float samples (-1...1) to 16-bit little-endian PCM.
    public static func pcm16(_ samples: UnsafeBufferPointer<Float>) -> Data {
        var d = Data(capacity: samples.count * 2)
        for s in samples {
            let v = Int16(max(-1, min(1, s)) * Float(Int16.max))
            withUnsafeBytes(of: v.littleEndian) { d.append(contentsOf: $0) }
        }
        return d
    }
}

/// The pieces of a multipart/form-data body written as a stream: fields
/// and the file header first, the file bytes as they come, then the end.
public struct MultipartStream: Sendable {
    public let boundary: String

    public init(boundary: String = "nurvoice-" + UUID().uuidString.lowercased()) {
        self.boundary = boundary
    }

    public var contentType: String { "multipart/form-data; boundary=\(boundary)" }

    public func head(fields: [(String, String)], fileField: String = "file", fileName: String, mime: String) -> Data {
        var s = ""
        for (name, value) in fields {
            s += "--\(boundary)\r\nContent-Disposition: form-data; name=\"\(name)\"\r\n\r\n\(value)\r\n"
        }
        s += "--\(boundary)\r\nContent-Disposition: form-data; name=\"\(fileField)\"; filename=\"\(fileName)\"\r\n"
        s += "Content-Type: \(mime)\r\n\r\n"
        return Data(s.utf8)
    }

    public var tail: Data { Data("\r\n--\(boundary)--\r\n".utf8) }
}

// MARK: - Two microphones

/// A conversation recorded by the PC and, at the same table, by the phone.
/// The phone's recording is laid over the PC's recording as a `phone`
/// track once sync has brought the PC's recording to the phone. Start
/// times come from both devices' clocks (both NTP-synced); the offset is
/// the difference of the two start times.
public enum SecondMic {
    public static let origin = "second-mic"

    public struct Candidate: Sendable, Equatable {
        public var id: String
        public var startedMs: UInt64
        public var durationMs: UInt64
        public var source: String?
        public var isMeeting: Bool

        public init(id: String, startedMs: UInt64, durationMs: UInt64, source: String?, isMeeting: Bool) {
            self.id = id
            self.startedMs = startedMs
            self.durationMs = durationMs
            self.source = source
            self.isMeeting = isMeeting
        }
    }

    public struct Match: Sendable, Equatable {
        public var recording: String
        /// Where the phone's audio starts in the PC recording (negative:
        /// the phone started first).
        public var offsetMs: Int64
        public var overlapMs: UInt64
    }

    /// The PC recording the phone's take belongs to: the conversation with
    /// the largest overlap, if it covers at least `minShare` of the phone's
    /// take. Recordings from this phone (`ios…` sources) never match.
    public static func match(phoneStartMs: UInt64, phoneDurationMs: UInt64, candidates: [Candidate],
                             minShare: Double = 0.5) -> Match? {
        guard phoneDurationMs > 0 else { return nil }
        let pEnd = phoneStartMs + phoneDurationMs
        var best: Match?
        for c in candidates where c.isMeeting && !(c.source ?? "").hasPrefix("ios") {
            let cEnd = c.startedMs + c.durationMs
            let lo = max(phoneStartMs, c.startedMs)
            let hi = min(pEnd, cEnd)
            guard hi > lo else { continue }
            let overlap = hi - lo
            guard Double(overlap) >= minShare * Double(phoneDurationMs) else { continue }
            if overlap > (best?.overlapMs ?? 0) {
                best = Match(recording: c.id, offsetMs: Int64(phoneStartMs) - Int64(c.startedMs), overlapMs: overlap)
            }
        }
        return best
    }

    /// Phone takes still waiting for their PC recording. Kept in a small
    /// file; a take nobody claims within `maxAgeMs` stays a recording of
    /// its own.
    public struct Pending: Codable, Sendable, Equatable {
        public struct Take: Codable, Sendable, Equatable {
            public var recording: String
            public var startedMs: UInt64
            public var durationMs: UInt64
            public var addedMs: UInt64

            public init(recording: String, startedMs: UInt64, durationMs: UInt64, addedMs: UInt64) {
                self.recording = recording
                self.startedMs = startedMs
                self.durationMs = durationMs
                self.addedMs = addedMs
            }
        }

        public static let fileName = "second-mic.json"
        public static let maxAgeMs: UInt64 = 7 * 24 * 3_600_000

        public var takes: [Take] = []

        public init(takes: [Take] = []) {
            self.takes = takes
        }

        /// Drops takes older than the limit; returns them.
        public mutating func expire(now: UInt64) -> [Take] {
            let old = takes.filter { now > $0.addedMs + Self.maxAgeMs }
            takes.removeAll { now > $0.addedMs + Self.maxAgeMs }
            return old
        }

        /// A take got another id; the wait for its PC recording goes on.
        public mutating func replace(recording old: String, with new: String) {
            for i in takes.indices where takes[i].recording == old { takes[i].recording = new }
        }

        public static func read(from url: URL) -> Pending {
            guard let data = try? Data(contentsOf: url),
                  let p = try? JSONDecoder().decode(Pending.self, from: data) else { return Pending() }
            return p
        }

        public func write(to url: URL) throws {
            try FileManager.default.createDirectory(at: url.deletingLastPathComponent(), withIntermediateDirectories: true)
            try JSONEncoder().encode(self).write(to: url, options: [.atomic])
        }
    }
}
