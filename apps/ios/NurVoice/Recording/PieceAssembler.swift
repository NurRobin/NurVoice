import AudioToolbox
import AVFoundation
import Foundation

/// Joins the segment files of one piece into one `.m4a` without
/// re-encoding. ADTS segments (`.aac`, one continuous stream per piece)
/// are copied packet by packet into an MPEG-4 file; `.m4a` segments from
/// older builds go through a passthrough export of a composition.
enum PieceAssembler {
    enum Failure: LocalizedError {
        case noReadableSegment
        case exportUnavailable
        case audioFile(String, OSStatus)

        var errorDescription: String? {
            switch self {
            case .noReadableSegment: String(localized: "No readable audio section.")
            case .exportUnavailable: String(localized: "Audio could not be joined.")
            case .audioFile(let step, let status): String(localized: "Audio could not be joined (\(step) \(status)).")
            }
        }
    }

    /// Whether a segment file can be read (an `.m4a` segment open during a
    /// crash usually cannot: its `moov` atom was never written; an ADTS one
    /// can once trimmed to complete frames).
    static func isReadable(_ url: URL) async -> Bool {
        let asset = AVURLAsset(url: url)
        guard let tracks = try? await asset.loadTracks(withMediaType: .audio), !tracks.isEmpty,
              let duration = try? await asset.load(.duration) else { return false }
        return duration.seconds > 0
    }

    /// Writes `segments` (in order) into `output`.
    static func assemble(_ segments: [URL], into output: URL) async throws {
        guard !segments.isEmpty else { throw Failure.noReadableSegment }
        if segments.allSatisfy({ $0.pathExtension.lowercased() == "aac" }) {
            try remuxADTS(segments, into: output)
            return
        }
        if segments.count == 1 {
            try? FileManager.default.removeItem(at: output)
            try FileManager.default.copyItem(at: segments[0], to: output)
            return
        }
        let composition = AVMutableComposition()
        guard let track = composition.addMutableTrack(withMediaType: .audio,
                                                      preferredTrackID: kCMPersistentTrackID_Invalid) else {
            throw Failure.exportUnavailable
        }
        var cursor = CMTime.zero
        for url in segments {
            let asset = AVURLAsset(url: url)
            guard let src = try await asset.loadTracks(withMediaType: .audio).first else { continue }
            let range = try await src.load(.timeRange)
            try track.insertTimeRange(range, of: src, at: cursor)
            cursor = cursor + range.duration
        }
        guard cursor > .zero else { throw Failure.noReadableSegment }
        guard let export = AVAssetExportSession(asset: composition, presetName: AVAssetExportPresetPassthrough) else {
            throw Failure.exportUnavailable
        }
        try? FileManager.default.removeItem(at: output)
        try await export.export(to: output, as: .m4a)
    }

    /// The AAC packets of all ADTS segments, in order, into one MPEG-4
    /// file (the recorder's segments, or a take from the watch). The
    /// encoder delay at the start is marked as priming, so the file starts
    /// with the first recorded sample.
    static func remuxADTS(_ segments: [URL], into output: URL) throws {
        func check(_ status: OSStatus, _ step: String) throws {
            if status != noErr { throw Failure.audioFile(step, status) }
        }
        try? FileManager.default.removeItem(at: output)
        var out: AudioFileID?
        defer { if let out { AudioFileClose(out) } }
        var written: Int64 = 0
        for url in segments {
            var file: AudioFileID?
            try check(AudioFileOpenURL(url as CFURL, .readPermission, kAudioFileAAC_ADTSType, &file), "open")
            guard let f = file else { continue }
            defer { AudioFileClose(f) }
            var asbd = AudioStreamBasicDescription()
            var size = UInt32(MemoryLayout<AudioStreamBasicDescription>.size)
            try check(AudioFileGetProperty(f, kAudioFilePropertyDataFormat, &size, &asbd), "format")
            if out == nil {
                try check(AudioFileCreateWithURL(output as CFURL, kAudioFileM4AType, &asbd, .eraseFile, &out),
                          "create")
                var cookieSize: UInt32 = 0
                if AudioFileGetPropertyInfo(f, kAudioFilePropertyMagicCookieData, &cookieSize, nil) == noErr,
                   cookieSize > 0, let o = out {
                    var cookie = [UInt8](repeating: 0, count: Int(cookieSize))
                    try check(AudioFileGetProperty(f, kAudioFilePropertyMagicCookieData, &cookieSize, &cookie), "cookie")
                    try check(AudioFileSetProperty(o, kAudioFilePropertyMagicCookieData, cookieSize, cookie), "cookie")
                }
            }
            guard let o = out else { throw Failure.exportUnavailable }
            var packets: Int64 = 0
            size = UInt32(MemoryLayout<Int64>.size)
            try check(AudioFileGetProperty(f, kAudioFilePropertyAudioDataPacketCount, &size, &packets), "count")
            var maxPacket: UInt32 = 0
            size = UInt32(MemoryLayout<UInt32>.size)
            try check(AudioFileGetProperty(f, kAudioFilePropertyPacketSizeUpperBound, &size, &maxPacket), "size")
            let chunk: UInt32 = 256
            var bytes = [UInt8](repeating: 0, count: Int(max(maxPacket, 1536) * chunk))
            var descs = [AudioStreamPacketDescription](repeating: .init(), count: Int(chunk))
            var start: Int64 = 0
            while start < packets {
                var n = chunk
                var count = UInt32(bytes.count)
                try check(AudioFileReadPacketData(f, false, &count, &descs, start, &n, &bytes), "read")
                if n == 0 { break }
                try check(AudioFileWritePackets(o, false, count, descs, written, &n, bytes), "write")
                written += Int64(n)
                start += Int64(n)
            }
        }
        guard let o = out, written > 0 else { throw Failure.noReadableSegment }
        let frames = written * 1024
        let priming = Int32(min(Int64(AdtsEncoder.primingFrames), frames))
        var table = AudioFilePacketTableInfo(mNumberValidFrames: frames - Int64(priming), mPrimingFrames: priming,
                                             mRemainderFrames: 0)
        // only a hint for players; without it the file starts 44 ms later
        _ = AudioFileSetProperty(o, kAudioFilePropertyPacketTableInfo,
                                 UInt32(MemoryLayout<AudioFilePacketTableInfo>.size), &table)
    }

    /// Duration of an audio file in milliseconds.
    static func durationMs(_ url: URL) async -> UInt64 {
        guard let d = try? await AVURLAsset(url: url).load(.duration), d.seconds.isFinite else { return 0 }
        return UInt64(max(0, d.seconds * 1000))
    }
}
