import AVFoundation
import Foundation
import NurVoiceKit
import Observation

/// Plays a recording and follows the transcript. Pieces of a recording
/// (after a call) are laid out at their offsets, so transcript times and
/// player times agree. Audio that is not on the phone is streamed from
/// the node over a direct route, or else fetched through the core (iroh
/// included) into the cache and played from there.
@MainActor
@Observable
final class PlayerModel {
    private(set) var isPlaying = false
    private(set) var positionMs: UInt64 = 0
    private(set) var durationMs: UInt64 = 0
    private(set) var currentLine: Int?
    private(set) var isStreaming = false
    /// Share of the audio fetched so far while it comes from the PC
    /// through the core; nil when nothing is being fetched.
    private(set) var fetchProgress: Double?
    private(set) var error: String?
    /// Loudness of the recording in equal slices (0…1) for the scrubber;
    /// empty while the audio is not on the phone.
    private(set) var wellen: [Float] = []

    @ObservationIgnored private var player: AVPlayer?
    @ObservationIgnored private var observer: Any?
    @ObservationIgnored private var follower = TranscriptFollower(lines: [])
    /// One loader per streamed piece; the assets hold them only weakly.
    @ObservationIgnored private var streamLoaders: [BlobStreamLoader] = []
    @ObservationIgnored private var endObserver: NSObjectProtocol?
    /// Counts loads, so a fetch that ends after the next load is dropped.
    @ObservationIgnored private var generation = 0

    /// Where audio fetched from the PC for playing is kept. iOS may clear
    /// it when space runs low; the core fetches it again then.
    static var cacheDirectory: URL {
        FileManager.default.urls(for: .cachesDirectory, in: .userDomainMask)[0]
            .appendingPathComponent("audio", isDirectory: true)
    }

    /// Loads the recording. `stream` returns a plan for audio not on the
    /// phone (the core's `audioDownload`), or nil without a direct route.
    /// `fetch` brings one track's audio over whatever route works (the
    /// core's `fetchAudio`) and answers the local file.
    func load(
        detail: RecordingDetail,
        lines: [TimedLine],
        stream: (String) -> TransferRequest?,
        fetch: (String, FetchProgress) async throws -> String
    ) async {
        unload()
        let gen = generation
        follower = TranscriptFollower(lines: lines)
        durationMs = detail.summary.durationMs
        let tracks = detail.tracks.sorted { $0.offsetMs < $1.offsetMs }
        do {
            let item: AVPlayerItem
            if tracks.isEmpty {
                error = String(localized: "There is no audio for this recording.")
                return
            } else if tracks.allSatisfy({ $0.localPath != nil }) {
                item = AVPlayerItem(asset: try await composition(of: tracks.map(Self.localPiece)))
                isStreaming = false
                messeWellen(tracks, generation: gen)
            } else if let plans = Self.streamPlans(tracks, stream: stream) {
                var loaders: [BlobStreamLoader] = []
                let pieces = tracks.map { t in
                    guard let plan = plans[t.hash] else { return Self.localPiece(t) }
                    let loader = BlobStreamLoader(request: plan, mime: t.mime, size: t.size)
                    loaders.append(loader)
                    return (asset: loader.makeAsset(hash: t.hash), offsetMs: t.offsetMs)
                }
                streamLoaders = loaders
                let asset = try await composition(of: pieces)
                guard gen == generation else { return }
                item = AVPlayerItem(asset: asset)
                isStreaming = true
            } else {
                // no direct route: every missing piece comes through the core
                guard let local = await fetchMissing(tracks, generation: gen, fetch: fetch) else { return }
                let asset = try await composition(of: local.map(Self.localPiece))
                guard gen == generation else { return }
                item = AVPlayerItem(asset: asset)
                isStreaming = false
                messeWellen(local, generation: gen)
            }
            guard gen == generation else { return }
            let p = AVPlayer(playerItem: item)
            player = p
            endObserver = NotificationCenter.default.addObserver(
                forName: AVPlayerItem.didPlayToEndTimeNotification, object: item, queue: .main
            ) { [weak self] _ in
                Task { @MainActor in self?.pause() }
            }
        } catch {
            if gen == generation { self.error = error.localizedDescription }
        }
    }

    /// Fetches the tracks without a local file one after the other and
    /// answers all tracks with their files, or nil (with `error` set) when
    /// a piece could not be fetched or a newer load took over.
    private func fetchMissing(
        _ tracks: [TrackView],
        generation gen: Int,
        fetch: (String, FetchProgress) async throws -> String
    ) async -> [TrackView]? {
        let missing = tracks.filter { $0.localPath == nil }
        let total = Double(max(1, missing.reduce(UInt64(0)) { $0 + $1.size }))
        var done: UInt64 = 0
        fetchProgress = 0
        defer { if gen == generation { fetchProgress = nil } }
        var out = tracks
        do {
            for i in out.indices where out[i].localPath == nil {
                let before = done
                let relay = FetchProgressRelay { [weak self] received in
                    Task { @MainActor in
                        guard let self, self.generation == gen, self.fetchProgress != nil else { return }
                        self.fetchProgress = min(1, Double(before + received) / total)
                    }
                }
                out[i].localPath = try await fetch(out[i].hash, relay)
                guard gen == generation else { return nil }
                done += out[i].size
            }
            return out
        } catch {
            guard gen == generation else { return nil }
            self.error = Self.fetchFailure(error)
            return nil
        }
    }

    private static func fetchFailure(_ error: Error) -> String {
        switch error as? MobileError {
        case .Unreachable?, .NotPaired?:
            String(localized: "The audio is only on the PC, and the PC cannot be reached right now.")
        case .Network(let m)?:
            String(localized: "The audio could not be loaded from the PC: \(m)")
        default:
            String(localized: "The audio could not be loaded. \(userMessage(error))")
        }
    }

    func toggle() {
        isPlaying ? pause() : play()
    }

    func play() {
        guard let player else { return }
        // switching the shared session to playback would take the
        // microphone from a running recording
        let app = AppModel.shared
        if app.recorder.isRecording || app.radioMic.isStreaming {
            error = String(localized: "Nothing plays during a recording.")
            return
        }
        error = nil
        try? AVAudioSession.sharedInstance().setCategory(.playback, mode: .spokenAudio)
        try? AVAudioSession.sharedInstance().setActive(true)
        // The time observer only exists while playing: no ticks when idle.
        observer = player.addPeriodicTimeObserver(forInterval: CMTime(value: 1, timescale: 4), queue: .main) {
            [weak self] t in
            let ms = t.seconds.isFinite ? UInt64(max(0, t.seconds) * 1000) : 0
            Task { @MainActor in self?.tick(ms) }
        }
        player.play()
        isPlaying = true
    }

    func pause() {
        player?.pause()
        if let o = observer { player?.removeTimeObserver(o) }
        observer = nil
        isPlaying = false
    }

    /// Jumps to a transcript line ("Satz antippen springt").
    func jump(toLine index: Int) {
        guard index < follower.lines.count else { return }
        seek(toMs: follower.seekTarget(for: index))
        if !isPlaying { play() }
    }

    /// Where the transcript's sentences start, for the scrub haptics.
    var saetze: [UInt64] { follower.lines.map(\.startMs) }

    func seek(toMs ms: UInt64) {
        player?.seek(to: CMTime(value: CMTimeValue(ms), timescale: 1000), toleranceBefore: .zero, toleranceAfter: .zero)
        tick(ms)
    }

    func skip(seconds: Int64) {
        let target = Int64(positionMs) + seconds * 1000
        seek(toMs: UInt64(max(0, target)))
    }

    func unload() {
        generation += 1
        fetchProgress = nil
        pause()
        if let e = endObserver { NotificationCenter.default.removeObserver(e) }
        endObserver = nil
        player = nil
        streamLoaders = []
        positionMs = 0
        currentLine = nil
        error = nil
        wellen = []
    }

    /// Eight values a second, so the disc can draw the level at its own
    /// scale (24° a second), but at least 90 for the scrubber.
    nonisolated static func wellenAnzahl(dauerMs: UInt64) -> Int {
        min(8 * 4 * 3600, max(90, Int(Double(dauerMs) / 1000 * 8)))
    }

    /// Values of `wellen` per second of the recording.
    var wellenRate: Double {
        durationMs > 0 ? Double(wellen.count) / (Double(durationMs) / 1000) : 0
    }

    /// Reads the local audio once, off the main thread, into `wellen`.
    private func messeWellen(_ tracks: [TrackView], generation gen: Int) {
        let teile = tracks.compactMap { t in t.localPath.map { (path: $0, offsetMs: t.offsetMs) } }
        let dauer = durationMs
        Task { [weak self] in
            let w = await Task.detached(priority: .utility) {
                PlayerModel.wellenform(teile, dauerMs: dauer, anzahl: PlayerModel.wellenAnzahl(dauerMs: dauer))
            }.value
            guard let self, gen == self.generation else { return }
            self.wellen = w
        }
    }

    /// A newer transcript of the loaded recording: the sentences to follow
    /// change, the audio and the position stay.
    func setzeZeilen(_ lines: [TimedLine]) {
        follower = TranscriptFollower(lines: lines)
        tick(positionMs)
    }

    #if DEBUG
    /// A screenshot scene's player: a length, a level curve and a position.
    func zeigeProbe(durationMs: UInt64, wellen: [Float], positionMs: UInt64, lines: [TimedLine]) {
        unload()
        follower = TranscriptFollower(lines: lines)
        self.durationMs = durationMs
        self.wellen = wellen
        tick(positionMs)
    }
    #endif

    /// The loudest RMS of every slice of the recording, scaled to the
    /// loudest slice. Pieces are placed at their offsets.
    nonisolated static func wellenform(_ teile: [(path: String, offsetMs: Int64)], dauerMs: UInt64,
                                       anzahl: Int) -> [Float] {
        var werte = [Float](repeating: 0, count: anzahl)
        let gesamt = Double(max(dauerMs, 1))
        for t in teile {
            guard let f = try? AVAudioFile(forReading: URL(fileURLWithPath: t.path)),
                  let buf = AVAudioPCMBuffer(pcmFormat: f.processingFormat, frameCapacity: 4096) else { continue }
            let rate = f.processingFormat.sampleRate
            var frame: AVAudioFramePosition = 0
            while (try? f.read(into: buf, frameCount: 4096)) != nil, buf.frameLength > 0 {
                guard let ch = buf.floatChannelData?[0] else { break }
                let n = Int(buf.frameLength)
                var summe: Float = 0
                var i = 0
                while i < n {
                    summe += ch[i] * ch[i]
                    i += 4
                }
                let rms = (summe / Float(max(1, n / 4))).squareRoot()
                let ms = Double(t.offsetMs) + Double(frame) / rate * 1000
                let b = min(anzahl - 1, max(0, Int(ms / gesamt * Double(anzahl))))
                werte[b] = max(werte[b], rms)
                frame += AVAudioFramePosition(n)
            }
        }
        let spitze = werte.max() ?? 0
        return spitze > 0 ? werte.map { $0 / spitze } : werte
    }

    private func tick(_ ms: UInt64) {
        positionMs = ms
        let line = follower.index(at: ms)
        if line != currentLine { currentLine = line }
    }

    private typealias Piece = (asset: AVURLAsset, offsetMs: Int64)

    /// A piece with its audio on the phone; callers make sure `localPath` is set.
    private static func localPiece(_ t: TrackView) -> Piece {
        (asset: AVURLAsset(url: URL(fileURLWithPath: t.localPath ?? "")), offsetMs: t.offsetMs)
    }

    /// A stream plan for every piece not on the phone, by hash, or nil
    /// when one of them has no direct route.
    private static func streamPlans(_ tracks: [TrackView],
                                    stream: (String) -> TransferRequest?) -> [String: TransferRequest]? {
        var plans: [String: TransferRequest] = [:]
        for t in tracks where t.localPath == nil {
            guard let plan = stream(t.hash) else { return nil }
            plans[t.hash] = plan
        }
        return plans
    }

    /// The pieces one after the other at their offsets, local files and
    /// streamed ones alike, so time and seeking span the whole recording.
    private func composition(of pieces: [Piece]) async throws -> AVAsset {
        if pieces.count == 1 { return pieces[0].asset }
        let comp = AVMutableComposition()
        guard let dst = comp.addMutableTrack(withMediaType: .audio, preferredTrackID: kCMPersistentTrackID_Invalid) else {
            return comp
        }
        var cursor = CMTime.zero
        for piece in pieces {
            guard let src = try await piece.asset.loadTracks(withMediaType: .audio).first else { continue }
            let range = try await src.load(.timeRange)
            let at = CMTime(value: CMTimeValue(max(0, piece.offsetMs)), timescale: 1000)
            // The pause of a call stays silent, so a later piece starts where it was recorded.
            if at > cursor {
                dst.insertEmptyTimeRange(CMTimeRange(start: cursor, duration: at - cursor))
                cursor = at
            }
            try dst.insertTimeRange(range, of: src, at: cursor)
            cursor = cursor + range.duration
        }
        return comp
    }
}

/// Hands the core's download progress (bytes of the current piece, from
/// the core's runtime) to the player.
final class FetchProgressRelay: FetchProgress, @unchecked Sendable {
    private let report: @Sendable (UInt64) -> Void

    init(_ report: @escaping @Sendable (UInt64) -> Void) {
        self.report = report
    }

    func progress(received: UInt64, total: UInt64) {
        report(received)
    }
}
